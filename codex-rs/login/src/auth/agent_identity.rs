use codex_agent_identity::AgentIdentityKey;
use codex_agent_identity::AgentTaskAuthorizationTarget;
use codex_agent_identity::authorization_header_for_agent_task;
use codex_agent_identity::normalize_chatgpt_base_url;
use codex_agent_identity::register_agent_task_blocking;
use codex_protocol::account::PlanType as AccountPlanType;
use once_cell::sync::OnceCell;
use std::sync::Arc;

use super::storage::AgentIdentityAuthRecord;

const DEFAULT_CHATGPT_BACKEND_BASE_URL: &str = "https://chatgpt.com/backend-api";

#[derive(Debug)]
pub struct AgentIdentityAuth {
    record: AgentIdentityAuthRecord,
    process_task_id: Arc<OnceCell<String>>,
}

impl Clone for AgentIdentityAuth {
    fn clone(&self) -> Self {
        Self {
            record: self.record.clone(),
            process_task_id: Arc::clone(&self.process_task_id),
        }
    }
}

impl AgentIdentityAuth {
    pub fn new(record: AgentIdentityAuthRecord) -> Self {
        Self {
            record,
            process_task_id: Arc::new(OnceCell::new()),
        }
    }

    pub fn initialize_runtime_blocking(
        &self,
        chatgpt_base_url: Option<String>,
    ) -> std::io::Result<()> {
        self.process_task_id
            .get_or_try_init(|| {
                let base_url = normalize_chatgpt_base_url(
                    chatgpt_base_url
                        .as_deref()
                        .unwrap_or(DEFAULT_CHATGPT_BACKEND_BASE_URL),
                );
                let record = self.record.clone();
                std::thread::Builder::new()
                    .name("agent-identity-runtime-init".to_string())
                    .spawn(move || {
                        register_agent_task_blocking(
                            &base_url,
                            AgentIdentityKey {
                                agent_runtime_id: &record.agent_runtime_id,
                                private_key_pkcs8_base64: &record.agent_private_key,
                            },
                        )
                        .map_err(std::io::Error::other)
                    })?
                    .join()
                    .map_err(|panic| {
                        let message = panic
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unknown panic");
                        std::io::Error::other(format!(
                            "agent identity runtime init panicked: {message}"
                        ))
                    })?
            })
            .map(|_| ())
    }

    pub fn authorization_header_value(&self) -> std::io::Result<String> {
        let process_task_id = self.process_task_id.get().ok_or_else(|| {
            std::io::Error::other("agent identity process task is not initialized")
        })?;
        authorization_header_for_agent_task(
            AgentIdentityKey {
                agent_runtime_id: &self.record.agent_runtime_id,
                private_key_pkcs8_base64: &self.record.agent_private_key,
            },
            AgentTaskAuthorizationTarget {
                agent_runtime_id: &self.record.agent_runtime_id,
                task_id: process_task_id,
            },
        )
        .map_err(std::io::Error::other)
    }

    pub fn account_id(&self) -> &str {
        &self.record.account_id
    }

    pub fn chatgpt_user_id(&self) -> &str {
        &self.record.chatgpt_user_id
    }

    pub fn email(&self) -> &str {
        &self.record.email
    }

    pub fn plan_type(&self) -> AccountPlanType {
        self.record.plan_type
    }

    pub fn is_fedramp_account(&self) -> bool {
        self.record.chatgpt_account_is_fedramp
    }
}
