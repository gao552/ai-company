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

use super::{
    departments, employees, positions, Assignment, Departure, EmployeeProfile, ManagerChange,
    Succession,
};
use ai_company_domain::{AgentId, DepartmentId, EmploymentId, PositionId};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    department_id: Uuid,
    position_id: Uuid,
    manager_employment_id: Option<Uuid>,
}
impl From<Job> for Assignment {
    fn from(j: Job) -> Self {
        Self {
            department_id: DepartmentId::from_uuid(j.department_id),
            position_id: PositionId::from_uuid(j.position_id),
            manager_id: j.manager_employment_id.map(EmploymentId::from_uuid),
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Change {
    employment_id: Uuid,
    version: i32,
    manager_employment_id: Uuid,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Exit {
    End,
    Suspend,
    Transfer(Job),
}

#[derive(Deserialize)]
#[serde(tag = "action", content = "payload", deny_unknown_fields)]
pub(super) enum Command {
    #[serde(rename = "agent.hired")]
    Hire {
        name: String,
        #[serde(default)]
        biography: String,
        #[serde(default)]
        personality: String,
        assignment: Job,
    },
    #[serde(rename = "agent.updated")]
    EditProfile {
        id: Uuid,
        version: i32,
        name: String,
        biography: String,
        personality: String,
    },
    #[serde(rename = "employment.rehired")]
    Rehire { agent_id: Uuid, assignment: Job },
    #[serde(rename = "employment.reassigned")]
    Reassign {
        id: Uuid,
        version: i32,
        assignment: Job,
    },
    #[serde(rename = "employment.suspended")]
    Suspend { id: Uuid, version: i32 },
    #[serde(rename = "employment.resumed")]
    Resume { id: Uuid, version: i32 },
    #[serde(rename = "employment.ended")]
    End { id: Uuid, version: i32 },
    #[serde(rename = "employment.handover")]
    Handover {
        id: Uuid,
        version: i32,
        successor_id: Uuid,
        successor_version: i32,
        successor_position_id: Option<Uuid>,
        department_version: Option<i32>,
        departure: Exit,
    },
    #[serde(rename = "company.reports_reassigned")]
    Reports { changes: Vec<Change> },
    #[serde(rename = "position.updated")]
    EditPosition {
        id: Uuid,
        version: i32,
        title: String,
        responsibilities: Vec<String>,
    },
    #[serde(rename = "position.archived")]
    ArchivePosition { id: Uuid, version: i32 },
    #[serde(rename = "department.created")]
    CreateDepartment {
        parent_id: Uuid,
        name: String,
        #[serde(default)]
        description: String,
    },
    #[serde(rename = "department.updated")]
    EditDepartment {
        id: Uuid,
        version: i32,
        name: String,
        description: String,
        #[serde(deserialize_with = "Option::deserialize")]
        parent_id: Option<Uuid>,
    },
    #[serde(rename = "department.archived")]
    ArchiveDepartment { id: Uuid, version: i32 },
    #[serde(rename = "department.leader_changed")]
    Leader {
        id: Uuid,
        version: i32,
        #[serde(deserialize_with = "Option::deserialize")]
        leader_employment_id: Option<Uuid>,
    },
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
        Hire {
            name,
            biography,
            personality,
            assignment,
        } => {
            let (agent, e) = service
                .hire(
                    EmployeeProfile {
                        name,
                        biography,
                        personality,
                    },
                    assignment.into(),
                )
                .await?;
            Ok(json!({"agent_id":agent.id.to_string(),"employment":employees::snapshot(&e)}))
        }
        EditProfile {
            id,
            version,
            name,
            biography,
            personality,
        } => {
            let a = service
                .update_profile(
                    AgentId::from_uuid(id),
                    version,
                    EmployeeProfile {
                        name,
                        biography,
                        personality,
                    },
                )
                .await?;
            Ok(json!({"id":a.id.to_string(),"version":a.version}))
        }
        Rehire {
            agent_id,
            assignment,
        } => Ok(employees::snapshot(
            &service
                .rehire(AgentId::from_uuid(agent_id), assignment.into())
                .await?,
        )),
        Reassign {
            id,
            version,
            assignment,
        } => Ok(employees::snapshot(
            &service
                .reassign(EmploymentId::from_uuid(id), version, assignment.into())
                .await?,
        )),
        Suspend { id, version } => Ok(employees::snapshot(
            &service
                .suspend(EmploymentId::from_uuid(id), version)
                .await?,
        )),
        Resume { id, version } => Ok(employees::snapshot(
            &service.resume(EmploymentId::from_uuid(id), version).await?,
        )),
        End { id, version } => Ok(employees::snapshot(
            &service
                .end_employment(EmploymentId::from_uuid(id), version)
                .await?,
        )),
        Handover {
            id,
            version,
            successor_id,
            successor_version,
            successor_position_id,
            department_version,
            departure,
        } => {
            let plan = Succession {
                outgoing: EmploymentId::from_uuid(id),
                outgoing_version: version,
                successor: EmploymentId::from_uuid(successor_id),
                successor_version,
                successor_position: successor_position_id.map(PositionId::from_uuid),
                department_version,
                departure: match departure {
                    Exit::End => Departure::End,
                    Exit::Suspend => Departure::Suspend,
                    Exit::Transfer(a) => Departure::Transfer(a.into()),
                },
            };
            Ok(employees::snapshot(&service.handover(plan).await?))
        }
        Reports { changes } => {
            let batch: Vec<_> = changes
                .into_iter()
                .map(|c| ManagerChange {
                    employee: EmploymentId::from_uuid(c.employment_id),
                    version: c.version,
                    manager: EmploymentId::from_uuid(c.manager_employment_id),
                })
                .collect();
            Ok(Value::Array(
                service
                    .reassign_reports(&batch)
                    .await?
                    .iter()
                    .map(employees::snapshot)
                    .collect(),
            ))
        }
        EditPosition {
            id,
            version,
            title,
            responsibilities,
        } => Ok(positions::snapshot(
            &service
                .update_position(PositionId::from_uuid(id), version, &title, responsibilities)
                .await?,
        )),
        ArchivePosition { id, version } => Ok(positions::snapshot(
            &service
                .archive_position(PositionId::from_uuid(id), version)
                .await?,
        )),
        CreateDepartment {
            parent_id,
            name,
            description,
        } => Ok(departments::snapshot(
            &service
                .create_department(DepartmentId::from_uuid(parent_id), &name, &description)
                .await?,
        )),
        EditDepartment {
            id,
            version,
            name,
            description,
            parent_id,
        } => Ok(departments::snapshot(
            &service
                .update_department(
                    DepartmentId::from_uuid(id),
                    version,
                    &name,
                    &description,
                    parent_id.map(DepartmentId::from_uuid),
                )
                .await?,
        )),
        ArchiveDepartment { id, version } => Ok(departments::snapshot(
            &service
                .archive_department(DepartmentId::from_uuid(id), version)
                .await?,
        )),
        Leader {
            id,
            version,
            leader_employment_id,
        } => Ok(departments::snapshot(
            &service
                .set_department_leader(
                    DepartmentId::from_uuid(id),
                    version,
                    leader_employment_id.map(EmploymentId::from_uuid),
                )
                .await?,
        )),
        CreatePosition {
            title,
            responsibilities,
        } => {
            let p = service.create_position(&title, responsibilities).await?;
            Ok(super::positions::snapshot(&p))
        }
    }
}
