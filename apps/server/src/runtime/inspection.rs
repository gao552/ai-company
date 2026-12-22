//! Work-in-progress evidence is scoped to a single version. It is never a
//! delivery, a writable checkout of the author's files or a review decision.
use super::*;
use ai_company_application::delivery::Outputs;

pub(super) fn reminder(job: &Job) -> bool {
    job.purpose == "agenda"
        && job
            .coordination
            .as_ref()
            .is_some_and(|c| c["inspection"]["reminder"] == true)
}

pub(super) fn read_only(job: &Job) -> bool {
    job.purpose == "agenda"
        && job
            .coordination
            .as_ref()
            .is_some_and(|c| c["inspection"]["current"]["outputs"].is_object())
}

pub(super) struct View {
    pub job: Job,
    pub directory: Option<TempDirGuard>,
    pub images: Vec<RuntimeImage>,
}

/// Compact the model-facing copy only. The saved snapshot remains intact.
pub(super) async fn prepare(job: &Job, mount: bool) -> Result<Option<View>> {
    let Some(outputs) = job
        .coordination
        .as_ref()
        .and_then(|c| c["inspection"]["current"]["outputs"].as_object())
    else {
        return Ok(None);
    };
    let directory = if mount {
        let root = env::temp_dir().join(format!("ai-company-inspect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root)?;
        Some(TempDirGuard(root))
    } else {
        None
    };
    let store = resolve_artifact_store(None);
    // Git has already been frozen by the author's authorized output store.
    // No manager repository, live path or private transcript is consulted.
    let result = evidence::inspection_bundle(
        outputs,
        store.as_ref(),
        directory.as_ref().map(|dir| dir.0.as_path()),
    )
    .await;
    let mut copy = job.clone();
    let current = &mut copy.coordination.as_mut().unwrap()["inspection"]["current"];
    let bundle = match result {
        Ok(bundle) => bundle,
        Err(error) => {
            tracing::warn!(job=%job.id, %error, "inspection preview unavailable");
            current["outputs"] = json!({});
            current["unavailable"] = json!(outputs.keys().collect::<Vec<_>>());
            return Ok(Some(View {
                job: copy,
                directory,
                images: Vec::new(),
            }));
        }
    };
    if !bundle.unavailable.is_empty() {
        current["unavailable"] = json!(bundle.unavailable);
    }
    current["outputs"] = Value::Object(bundle.outputs_summary);
    current["previews"] = json!(bundle.preview_files);
    if mount {
        current["read_only_files"] = json!(bundle.written_files);
    }
    Ok(Some(View {
        job: copy,
        directory,
        images: bundle.images,
    }))
}

pub(super) async fn payload(settings: &Settings, job: &Job) -> Result<Value> {
    let Some(view) = prepare(job, false).await? else {
        return settings.payload(job);
    };
    let mut payload = settings.payload(&view.job)?;
    for image in view.images {
        let url = format!("data:{};base64,{}", image.mime_type, image.base64_data);
        payload["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":[
                {"type":"text","text":"阶段成果的只读预览。仅作检查依据。"},
                {"type":"image_url","image_url":{"url":url}}
            ]}));
    }
    Ok(payload)
}

/// Server-managed sessions contain a task's file map and/or its immutable
/// manifest. Never resolve an arbitrary artifact ID supplied by a model.
fn capture(
    job: &Job,
    session: &RuntimeSession,
    isolated: bool,
    key: &str,
    value: &Value,
) -> Option<Value> {
    if value.is_string() || value.is_i64() {
        return is_valid_output_value(value).then(|| value.clone());
    }
    let fields = value.as_object()?;
    if fields.len() != 1 {
        return None;
    }
    let path = fields
        .get("workspace")
        .or_else(|| fields.get("file"))?
        .as_str()?;
    if !workspace::private_path(path) || path == "." {
        return None;
    }
    let store = resolve_artifact_store(Some(session));
    if session.latest_manifest.is_some() {
        let ctx = DeliveryContext {
            isolated,
            shared_cwd: false,
            dsh_workspace_write: false,
            files: &session.files,
            workspace_dir: None,
            artifact_store: store.as_ref(),
            latest_manifest: session.latest_manifest.as_ref(),
            git_repo: None,
            latest_git_ref: None,
        };
        let frozen = workspace::private_output(job, &ctx, key, &json!({"workspace":path}), None);
        if isolated || frozen.is_some() {
            return frozen;
        }
    }
    if let Some(text) = session.files.get(path) {
        let v = json!(text);
        return is_valid_output_value(&v).then_some(v);
    }
    if isolated {
        return None;
    }
    // A shared folder is only consulted on an explicit workspace selection.
    if fields.contains_key("workspace") {
        if let Some(v) = workspace::capture(job, value, store.as_ref()) {
            return Some(v);
        }
    }
    workspace::capture_from(
        std::path::Path::new(session.workspace_dir.as_deref()?),
        path,
        store.as_ref()?,
    )
}

pub(super) fn resolve(job: &Job, step: &mut Step, bytes: Option<&[u8]>, isolated: bool) {
    if step.outcome != Outcome::Coordinate
        || !matches!(job.purpose.as_str(), "execute" | "integrate")
    {
        return;
    }
    let Ok(mut action) = serde_json::from_str::<Value>(&step.progress) else {
        return;
    };
    if !matches!(
        action["action"].as_str(),
        Some("show_progress" | "request_inspection")
    ) {
        return;
    }
    let session = bytes
        .and_then(|b| serde_json::from_slice::<RuntimeSession>(b).ok())
        .unwrap_or_default();
    let Some(items) = action["outputs"].as_object_mut() else {
        return;
    };
    for (key, value) in items {
        let Some(frozen) = capture(job, &session, isolated, key, value) else {
            step.outcome = Outcome::Continue;
            step.progress =
                "本次未展示。请使用实际文本、整数或本任务可读的具体文件或目录，仍可继续工作。"
                    .into();
            return;
        };
        *value = frozen;
    }
    step.progress = action.to_string();
}

/// Make progress visible without requiring the worker to request a check.
/// Only exact, declared file names count. Never guess by scanning folders.
pub(super) fn named_files(
    job: &Job,
    step: &Step,
    bytes: Option<&[u8]>,
    isolated: bool,
) -> Option<Outputs> {
    if step.outcome != Outcome::Continue
        || job.coordination.as_ref()?["inspection"]["can_share"] != true
    {
        return None;
    }
    let session = serde_json::from_slice::<RuntimeSession>(bytes?).ok()?;
    let manifest = if let Some(reference) = &session.latest_manifest {
        let store = resolve_artifact_store(Some(&session))?;
        let snapshot = store.load_manifest(&reference.manifest_id).ok()?;
        if snapshot.to_ref() != *reference {
            return None;
        }
        Some(snapshot)
    } else {
        None
    };
    let mut result = Outputs::new();
    for key in delivery_keys(job)? {
        if !workspace::private_path(&key) || key.split('/').any(|part| part.starts_with('.')) {
            continue;
        }
        let exact = manifest.as_ref().map_or_else(
            || session.files.contains_key(&key),
            |snapshot| snapshot.entries.iter().any(|entry| entry.path == key),
        );
        if !exact {
            continue;
        }
        if let Some(v) = capture(job, &session, isolated, &key, &json!({"file":key})) {
            if v.is_string() || matches_kind(&v, "artifact") {
                result.insert(key, v);
            }
        }
    }
    (!result.is_empty()).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_company_domain::EmploymentId;

    fn worker() -> Job {
        Job {
            id: uuid::Uuid::new_v4(),
            employment: EmploymentId::generate(),
            name: "美术".into(),
            position: "场景".into(),
            images: vec![],
            purpose: "execute".into(),
            steps: 0,
            coordination: Some(json!({"inspection":{"can_share":true}})),
            prompt: json!({"delivery_keys":["view.txt","other"],"work_prompt":"制作街景"})
                .to_string(),
            progress: String::new(),
        }
    }

    #[tokio::test]
    async fn named_checkpoint_excludes_private_siblings_and_remains_immutable() {
        let guard =
            TempDirGuard(env::temp_dir().join(format!("inspect-test-{}", uuid::Uuid::new_v4())));
        let root = guard.0.join("work");
        std::fs::create_dir_all(root.join("other")).unwrap();
        std::fs::write(root.join("view.txt"), "路口可见").unwrap();
        std::fs::write(root.join("other/private.txt"), "私人草稿").unwrap();
        let store = ArtifactStore::new(guard.0.join("store")).unwrap();
        let session = RuntimeSession {
            artifact_store_root: Some(store.root().to_string_lossy().into_owned()),
            latest_manifest: Some(
                store
                    .capture_directory(&root, &CaptureOptions::default())
                    .unwrap()
                    .to_ref(),
            ),
            ..RuntimeSession::default()
        };
        let bytes = serde_json::to_vec(&session).unwrap();
        std::fs::write(root.join("view.txt"), "修改版").unwrap();
        let job = worker();
        let step = Step {
            outcome: Outcome::Continue,
            progress: "稍后继续".into(),
            input_tokens: 1,
            output_tokens: 1,
        };
        let outputs = named_files(&job, &step, Some(&bytes), true).unwrap();
        assert_eq!(outputs.len(), 1);
        let raw = json!(outputs);
        let visible = raw.as_object().unwrap();
        let bundle = evidence::inspection_bundle(visible, Some(&store), None)
            .await
            .unwrap();
        assert!(bundle.unavailable.is_empty());
        assert!(bundle.outputs_summary["view.txt"]["text_excerpt"]
            .to_string()
            .contains("路口可见"));
        let unavailable = evidence::inspection_bundle(visible, None, None)
            .await
            .unwrap();
        assert_eq!(unavailable.unavailable, ["view.txt"]);
        assert!(unavailable.outputs_summary["view.txt"]
            .get("text_excerpt")
            .is_none());
        let artifact: ArtifactRef = serde_json::from_value(outputs["view.txt"].clone()).unwrap();
        assert_eq!(
            std::fs::read_to_string(store.blob_path(&artifact.sha256).unwrap()).unwrap(),
            "路口可见"
        );
        let mut request = parse_step_text(
            &json!({"action":"request_inspection",
            "outputs":{"view.txt":{"workspace":"view.txt"}},"progress":"继续"})
            .to_string(),
            1,
            2,
            &job,
        );
        resolve(&job, &mut request, Some(&bytes), true);
        assert_eq!(request.outcome, Outcome::Coordinate);
        assert_eq!(
            serde_json::from_str::<Value>(&request.progress).unwrap()["outputs"],
            json!(outputs)
        );
        for invalid in [
            json!({"workspace":"_inputs/source"}),
            json!({"file":"../other"}),
            json!(artifact),
        ] {
            assert!(capture(&job, &session, true, "view.txt", &invalid).is_none());
        }
    }

    #[tokio::test]
    async fn manager_sees_a_bounded_preview_and_only_the_selected_read_only_files() {
        let mut job = worker();
        job.purpose = "agenda".into();
        job.prompt = json!({"source":"personal"}).to_string();
        let body = "长文".repeat(8000);
        job.coordination = Some(json!({"inspection":{"reminder":true,
            "current":{"snapshot":uuid::Uuid::new_v4(),"outputs":{"view":body}}}}));
        assert_eq!(Settings::job_tier(&job), CapabilityTier::ReadOnlyInspect);
        let view = prepare(&job, true).await.unwrap().unwrap();
        let current = &view.job.coordination.as_ref().unwrap()["inspection"]["current"];
        assert!(!current.to_string().contains(&body));
        let path = current["read_only_files"][0].as_str().unwrap();
        assert_eq!(
            std::fs::read_to_string(view.directory.as_ref().unwrap().0.join(path)).unwrap(),
            body
        );
        let reply = parse_step_text(r#"{"action":"done"}"#, 1, 1, &view.job);
        assert_eq!(reply.outcome, Outcome::Done);
        assert!(reply.progress.is_empty());
        assert_ne!(
            parse_step_text(r#"{"action":"approve"}"#, 1, 1, &view.job).outcome,
            Outcome::Done
        );
    }
}
