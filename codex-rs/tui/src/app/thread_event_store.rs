//! Stores per-thread app-server events that must survive UI thread switches.
//!
//! The TUI can detach from one thread and attach to another without losing pending interactive
//! state such as approval prompts, request-user-input prompts, hook notifications, feedback
//! submission status, and active-turn metadata. This module keeps that replayable state beside the
//! latest thread snapshot so rebuilding a `ChatWidget` for a thread does not require asking the
//! app-server to resend every transient event.
//!
//! The store is intentionally bounded. If the buffer evicts app-server requests, the pending replay
//! tracker is notified so answered or no-longer-replayable prompts are not resurrected during a
//! later thread switch.

use std::collections::VecDeque;
use std::sync::Arc;

use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::ThreadRollbackResponse;
use codex_app_server_protocol::Turn;
use codex_app_server_protocol::TurnStatus;
use codex_protocol::protocol::GetHistoryEntryResponseEvent;
use tokio::sync::Mutex;
use tokio::sync::mpsc;

use super::pending_interactive_replay::PendingInteractiveReplayState;
use super::side::SideParentStatus;
use crate::app_command::AppCommand;
use crate::app_event::FeedbackCategory;
use crate::app_server_session::ThreadSessionState;
use crate::bottom_pane::FeedbackAudience;
use crate::chatwidget::ThreadInputState;

#[derive(Debug, Clone)]
pub(super) struct ThreadEventSnapshot {
    pub(super) session: Option<ThreadSessionState>,
    pub(super) turns: Vec<Turn>,
    pub(super) events: Vec<ThreadBufferedEvent>,
    pub(super) input_state: Option<ThreadInputState>,
}

/// Buffered event that can be replayed into a rebuilt thread UI.
///
/// Notifications and requests come from the app-server stream, history entry responses come from
/// explicit history fetches, and feedback events are local UI state. The replay rules are not the
/// same for every variant: app-server requests are filtered through `PendingInteractiveReplayState`
/// so completed approvals and answered user-input prompts do not reappear.
#[derive(Debug, Clone)]
pub(super) enum ThreadBufferedEvent {
    Notification(ServerNotification),
    Request(ServerRequest),
    HistoryEntryResponse(GetHistoryEntryResponseEvent),
    FeedbackSubmission(FeedbackThreadEvent),
}

/// Result of a feedback submission that belongs to a specific thread.
///
/// Feedback submission is initiated locally, but the visible status needs to survive thread
/// switches in the same way as app-server events. The event stores both routing metadata and the
/// final result so the rebuilt UI can show the same feedback state without resubmitting anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FeedbackThreadEvent {
    pub(super) category: FeedbackCategory,
    pub(super) include_logs: bool,
    pub(super) feedback_audience: FeedbackAudience,
    pub(super) result: Result<String, String>,
}

/// Bounded replay store for one thread's app-server and local UI events.
///
/// `session` and `turns` represent the latest authoritative snapshot. `buffer` contains transient
/// events that may not be present in that snapshot but still matter to the UI. `active_turn_id` is
/// derived from turn lifecycle notifications and snapshots so side-thread status can be computed
/// without scanning the whole buffer on every draw.
#[derive(Debug)]
pub(super) struct ThreadEventStore {
    pub(super) session: Option<ThreadSessionState>,
    pub(super) turns: Vec<Turn>,
    pub(super) buffer: VecDeque<ThreadBufferedEvent>,
    pub(super) pending_interactive_replay: PendingInteractiveReplayState,
    pub(super) active_turn_id: Option<String>,
    pub(super) input_state: Option<ThreadInputState>,
    pub(super) capacity: usize,
    pub(super) active: bool,
}

impl ThreadEventStore {
    /// Return whether a buffered event remains meaningful after a fresh session snapshot arrives.
    ///
    /// Session refresh replaces authoritative thread data, so ordinary replayed notifications can
    /// be dropped. Pending requests, hook lifecycle notices, and feedback status are retained
    /// because they represent UI obligations or local state that the snapshot does not fully
    /// replace.
    pub(super) fn event_survives_session_refresh(event: &ThreadBufferedEvent) -> bool {
        matches!(
            event,
            ThreadBufferedEvent::Request(_)
                | ThreadBufferedEvent::Notification(ServerNotification::HookStarted(_))
                | ThreadBufferedEvent::Notification(ServerNotification::HookCompleted(_))
                | ThreadBufferedEvent::FeedbackSubmission(_)
        )
    }

    /// Create an empty event store with a bounded replay buffer.
    ///
    /// The same capacity is used for both the channel and the retained buffer. Setting this too low
    /// can evict pending prompts before they are answered; setting it very high increases memory
    /// retained for inactive threads.
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            session: None,
            turns: Vec::new(),
            buffer: VecDeque::new(),
            pending_interactive_replay: PendingInteractiveReplayState::default(),
            active_turn_id: None,
            input_state: None,
            capacity,
            active: false,
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new_with_session(
        capacity: usize,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Self {
        let mut store = Self::new(capacity);
        store.session = Some(session);
        store.set_turns(turns);
        store
    }

    /// Replace the authoritative session snapshot and associated turn list.
    ///
    /// This does not clear the transient event buffer. Call `rebase_buffer_after_session_refresh`
    /// when the caller has received a fresh snapshot and wants to discard events made obsolete by
    /// that snapshot.
    pub(super) fn set_session(&mut self, session: ThreadSessionState, turns: Vec<Turn>) {
        self.session = Some(session);
        self.set_turns(turns);
    }

    /// Drop buffered events that are obsolete after a session refresh.
    ///
    /// This is the narrow cleanup step that keeps local obligations, such as pending approvals,
    /// while removing transient notifications that the refreshed turn list already represents.
    pub(super) fn rebase_buffer_after_session_refresh(&mut self) {
        self.buffer.retain(Self::event_survives_session_refresh);
    }

    fn set_turns(&mut self, turns: Vec<Turn>) {
        self.active_turn_id = turns
            .iter()
            .rev()
            .find(|turn| matches!(turn.status, TurnStatus::InProgress))
            .map(|turn| turn.id.clone());
        self.turns = turns;
    }

    /// Buffer an app-server notification and update derived replay metadata.
    ///
    /// Turn lifecycle notifications maintain `active_turn_id`. Interactive replay metadata is
    /// updated before insertion so later snapshots know whether pending requests should still be
    /// shown.
    pub(super) fn push_notification(&mut self, notification: ServerNotification) {
        self.pending_interactive_replay
            .note_server_notification(&notification);
        match &notification {
            ServerNotification::TurnStarted(turn) => {
                self.active_turn_id = Some(turn.turn.id.clone());
            }
            ServerNotification::TurnCompleted(turn) => {
                if self.active_turn_id.as_deref() == Some(turn.turn.id.as_str()) {
                    self.active_turn_id = None;
                }
            }
            ServerNotification::ThreadClosed(_) => {
                self.active_turn_id = None;
            }
            _ => {}
        }
        self.buffer
            .push_back(ThreadBufferedEvent::Notification(notification));
        if self.buffer.len() > self.capacity
            && let Some(removed) = self.buffer.pop_front()
            && let ThreadBufferedEvent::Request(request) = &removed
        {
            self.pending_interactive_replay
                .note_evicted_server_request(request);
        }
    }

    /// Buffer an app-server request that may need to be replayed after a thread switch.
    ///
    /// The pending replay tracker observes both insertion and eviction. Bypassing this method for
    /// interactive requests would make answered approvals or user-input prompts reappear at the
    /// wrong time.
    pub(super) fn push_request(&mut self, request: ServerRequest) {
        self.pending_interactive_replay
            .note_server_request(&request);
        self.buffer.push_back(ThreadBufferedEvent::Request(request));
        if self.buffer.len() > self.capacity
            && let Some(removed) = self.buffer.pop_front()
            && let ThreadBufferedEvent::Request(request) = &removed
        {
            self.pending_interactive_replay
                .note_evicted_server_request(request);
        }
    }

    /// Return pending requests that should be replayed into a newly built thread UI.
    ///
    /// The returned requests are cloned because the rebuilt UI owns its replay input, while the
    /// store must keep its buffer for future thread switches.
    pub(super) fn pending_replay_requests(&self) -> Vec<ServerRequest> {
        self.buffer
            .iter()
            .filter_map(|event| match event {
                ThreadBufferedEvent::Request(request)
                    if self
                        .pending_interactive_replay
                        .should_replay_snapshot_request(request) =>
                {
                    Some(request.clone())
                }
                ThreadBufferedEvent::Request(_)
                | ThreadBufferedEvent::Notification(_)
                | ThreadBufferedEvent::HistoryEntryResponse(_)
                | ThreadBufferedEvent::FeedbackSubmission(_) => None,
            })
            .collect()
    }

    /// Apply a rollback response as the new authoritative thread state.
    ///
    /// Rollback invalidates buffered transient events because their turn context may no longer
    /// exist. Keeping them would allow prompts or notifications from discarded turns to leak into
    /// the restored thread UI.
    pub(super) fn apply_thread_rollback(&mut self, response: &ThreadRollbackResponse) {
        self.turns = response.thread.turns.clone();
        self.buffer.clear();
        self.pending_interactive_replay = PendingInteractiveReplayState::default();
        self.active_turn_id = None;
    }

    /// Build a replay snapshot for reconstructing this thread's UI.
    ///
    /// The snapshot includes authoritative session data plus only the buffered events that are
    /// still replayable. App-server requests are filtered so completed interactive prompts are not
    /// resurrected.
    pub(super) fn snapshot(&self) -> ThreadEventSnapshot {
        ThreadEventSnapshot {
            session: self.session.clone(),
            turns: self.turns.clone(),
            // Thread switches replay buffered events into a rebuilt ChatWidget. Only replay
            // interactive prompts that are still pending, or answered approvals/input will reappear.
            events: self
                .buffer
                .iter()
                .filter(|event| match event {
                    ThreadBufferedEvent::Request(request) => self
                        .pending_interactive_replay
                        .should_replay_snapshot_request(request),
                    ThreadBufferedEvent::Notification(_)
                    | ThreadBufferedEvent::HistoryEntryResponse(_)
                    | ThreadBufferedEvent::FeedbackSubmission(_) => true,
                })
                .cloned()
                .collect(),
            input_state: self.input_state.clone(),
        }
    }

    pub(super) fn note_outbound_op<T>(&mut self, op: T)
    where
        T: Into<AppCommand>,
    {
        self.pending_interactive_replay.note_outbound_op(op);
    }

    pub(super) fn op_can_change_pending_replay_state<T>(op: T) -> bool
    where
        T: Into<AppCommand>,
    {
        PendingInteractiveReplayState::op_can_change_state(op)
    }

    pub(super) fn has_pending_thread_approvals(&self) -> bool {
        self.pending_interactive_replay
            .has_pending_thread_approvals()
    }

    /// Return whether this thread still owes a user-visible side-parent action.
    ///
    /// User input takes precedence over approval because a prompt asking the user to choose from
    /// options is more specific than a generic approval-needed badge.
    pub(super) fn side_parent_pending_status(&self) -> Option<SideParentStatus> {
        if self
            .pending_interactive_replay
            .has_pending_thread_user_input()
        {
            Some(SideParentStatus::NeedsInput)
        } else if self
            .pending_interactive_replay
            .has_pending_thread_approvals()
        {
            Some(SideParentStatus::NeedsApproval)
        } else {
            None
        }
    }

    pub(super) fn active_turn_id(&self) -> Option<&str> {
        self.active_turn_id.as_deref()
    }

    pub(super) fn clear_active_turn_id(&mut self) {
        self.active_turn_id = None;
    }
}

/// Channel and shared store used by app-server event forwarding for one thread.
///
/// The sender is handed to producers, while the receiver is owned by the active app loop. The store
/// is shared so thread-switching code can snapshot or update replay state without draining the
/// channel.
#[derive(Debug)]
pub(super) struct ThreadEventChannel {
    pub(super) sender: mpsc::Sender<ThreadBufferedEvent>,
    pub(super) receiver: Option<mpsc::Receiver<ThreadBufferedEvent>>,
    pub(super) store: Arc<Mutex<ThreadEventStore>>,
}

impl ThreadEventChannel {
    pub(super) fn new(capacity: usize) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        Self {
            sender,
            receiver: Some(receiver),
            store: Arc::new(Mutex::new(ThreadEventStore::new(capacity))),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn new_with_session(
        capacity: usize,
        session: ThreadSessionState,
        turns: Vec<Turn>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(capacity);
        Self {
            sender,
            receiver: Some(receiver),
            store: Arc::new(Mutex::new(ThreadEventStore::new_with_session(
                capacity, session, turns,
            ))),
        }
    }
}
