use crate::{employees::page, error::ApiError, request::Context};
use ai_company_application::ports::{Actor, OrganizationTransaction};
use axum::{extract::Query, Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pagination {
    limit: Option<u32>,
    offset: Option<u32>,
}

pub(super) async fn list<T: OrganizationTransaction>(
    Extension(ctx): Context<T>,
    Query(p): Query<Pagination>,
) -> Result<Json<Vec<Value>>, ApiError> {
    let records = ctx.service().audits(page(p.limit, p.offset)?).await?;
    Ok(Json(records.into_iter().map(|row|{
        let e=row.entry;
        let actor=match e.actor{
            Actor::Human(id)=>json!({"type":"human","id":id.to_string()}),
            Actor::Agent(id)=>json!({"type":"agent","id":id.to_string()}),
            Actor::System=>json!({"type":"system"}),
        };
        json!({"id":row.id,"request_id":e.request_id,"actor":actor,"action":e.action,"target_type":e.target_type,
            "target_id":e.target_id,"before":e.before,"after":e.after,"reason":e.reason,"occurred_at":row.occurred_at.to_rfc3339()})
    }).collect()))
}
