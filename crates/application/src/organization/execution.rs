use super::{OrganizationError as Error, OrganizationService, Result};
use crate::{
    ports::{OrganizationStore, OrganizationTransaction},
    request::RequestStore,
};
use ai_company_domain::HumanId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

/// 仅在申请已锁定、版本匹配并进入 executing 后创建。外部调用方不能组装执行许可。
pub struct Execution {
    pub(super) human: HumanId,
    pub(super) request_id: Uuid,
    pub(super) action: String,
    pub(super) payload: Value,
}

impl Execution {
    pub async fn run<T: OrganizationTransaction>(self, tx: T) -> Result<Value> {
        let scope = RequestStore::from_transaction(tx, self.human, self.request_id);
        let service = OrganizationService {
            store: &scope,
            human: self.human,
            approved_action: Some(&self.action),
        };
        let saved = dispatch(&service, parse(&self.action, self.payload)?).await?;
        scope.commit(None).await?;
        Ok(saved)
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", content = "payload", deny_unknown_fields)]
pub(super) enum Command {
    #[serde(rename = "position.created")]
    CreatePosition {
        title: String,
        #[serde(default)]
        responsibilities: Vec<String>,
    },
}

pub(super) fn parse(action: &str, payload: Value) -> Result<Command> {
    serde_json::from_value(json!({"action":action,"payload":payload}))
        .map_err(|_| Error::InvalidApproval)
}

async fn dispatch<S: OrganizationStore>(
    service: &OrganizationService<'_, S>,
    command: Command,
) -> Result<Value> {
    use Command::*;
    match command {
        CreatePosition {
            title,
            responsibilities,
        } => {
            let p = service.create_position(&title, responsibilities).await?;
            Ok(super::positions::snapshot(&p))
        }
    }
}
