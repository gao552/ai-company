//! Read the original work facts on demand. Only employee-authored conclusions
//! and references to the selected facts are written to personal knowledge.
use super::{db_error, page, Result, Tx};
use ai_company_application::knowledge::EvidencePart;
use serde_json::{json, Value};
use uuid::Uuid;

pub(super) async fn history(
    tx: &mut Tx<'_>,
    owner: Uuid,
    task: Option<Uuid>,
    query: &str,
    offset: u32,
) -> Result<Value> {
    let items = sqlx::query_scalar(
        "SELECT jsonb_strip_nulls(jsonb_build_object(
            'record',id,'kind',kind,'title',left(title,160),'task_id',task_id,
            'task_version',task_version,'submission_version',submission_version,
            'preview_version',preview_version,'occurred_at',occurred_at,
            'employee',employee,'author',author,'human',human,
            'excerpt',left(CASE kind WHEN 'submit' THEN delivery
                WHEN 'verification' THEN report->>'evidence' ELSE feedback END,160),
            'outcome',report->>'outcome'))
         FROM personal_work($1)
         WHERE ($2::uuid IS NULL OR task_id=$2) AND ($3='' OR
            strpos(lower(concat_ws(' ',title,criteria,delivery,question,feedback,report::text)),lower($3))>0
            OR (kind IN ('submit','inspection') AND strpos(lower(outputs::text),lower($3))>0))
         ORDER BY occurred_at DESC,id LIMIT 13 OFFSET $4",
    )
    .bind(owner)
    .bind(task)
    .bind(query)
    .bind(i64::from(offset))
    .fetch_all(&mut **tx)
    .await
    .map_err(db_error)?;
    Ok(page(items, offset))
}

pub(super) async fn read(
    tx: &mut Tx<'_>,
    owner: Uuid,
    record: Uuid,
    part: &EvidencePart,
    offset: u32,
) -> Result<Option<Value>> {
    let result = match part {
        EvidencePart::Metadata => sqlx::query_scalar(
            "SELECT jsonb_build_object('record',id,'kind',kind,
                'metadata',jsonb_strip_nulls(jsonb_build_object(
                    'task_id',task_id,'task_version',task_version,'submission_version',submission_version,
                    'snapshot',snapshot,'preview_version',preview_version,'sha256',sha256,
                    'employee',employee,'author',author,'human',human,'occurred_at',occurred_at,
                    'objective',title,'criteria',criteria,'delivery',delivery,'question',question,
                    'feedback',feedback,'report',report)))
             FROM personal_work($1) WHERE id=$2",
        )
        .bind(owner)
        .bind(record)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?,
        EvidencePart::Snapshot => {
            let text: Option<String> = sqlx::query_scalar(
                "SELECT substr(jsonb_build_object('outputs',outputs,'snapshots',snapshots)::text,$3,4001)
                 FROM personal_work($1) WHERE id=$2",
            )
            .bind(owner)
            .bind(record)
            .bind(i32::try_from(offset).unwrap_or(i32::MAX).saturating_add(1))
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
            text.map(|text| {
                let mut chars = text.chars();
                let body: String = chars.by_ref().take(4000).collect();
                let next = chars.next().map(|_| u64::from(offset) + 4000);
                json!({"record":record,"text":body,"next_offset":next})
            })
        }
        _ => None,
    };
    Ok(result)
}
