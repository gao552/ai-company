//! A visual question uses its own short-lived, tool-free Codex process.
use super::*;
use crate::dsh::isolated::Observation;
use std::sync::atomic::{AtomicU64, Ordering};

impl CodexRuntime {
    pub(super) async fn observe(
        &self,
        question: String,
        images: Vec<RuntimeImage>,
        emit: EventCallback<'_>,
    ) -> Result<Observation> {
        let mut client = Client::start(self, &self.neutral_dir()?, None, false).await?;
        let (id, _) = self.isolated(&mut client, IsolatedThread::Observer).await?;
        let params = json!({
            "threadId":id, "input":turn_input(question, &images), "effort":self.effort,
        });
        // A failed model response can still have billable requests. Count
        // each reported step once, independently of the main turn's usage.
        let input = AtomicU64::new(0);
        let output = AtomicU64::new(0);
        let meter = |mut event| {
            if let RuntimeEvent::StepUsage(ref mut usage) = event {
                if usage.usage_kind == Some("codex") {
                    usage.usage_kind = Some("codex_vision");
                    input.fetch_add(usage.input_tokens, Ordering::Relaxed);
                    output.fetch_add(usage.output_tokens, Ordering::Relaxed);
                }
            }
            emit(event);
        };
        // Access::None rejects even dynamic tool requests. Boxing breaks the
        // static cycle from the parent turn's read_image handler.
        let answer = match Box::pin(client.turn(&id, params, Access::None, &meter)).await {
            Ok(result) => Some(result.text),
            Err(error) if error.is::<client::TurnFailed>() => None,
            Err(error) => return Err(error),
        };
        Ok(Observation {
            answer,
            input: input.into_inner().try_into()?,
            output: output.into_inner().try_into()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_has_only_the_selected_question_images_and_no_tools() {
        let params = IsolatedThread::Observer.params(Some("fixture"));
        assert_eq!(params["model"], "fixture");
        assert_eq!(params["ephemeral"], true);
        assert_eq!(params["isolatedDynamicTools"], true);
        assert_eq!(params["environments"], json!([]));
        assert_eq!(params["dynamicTools"], json!([]));
        assert!(!params.to_string().contains("JSON"));
        let image = RuntimeImage {
            mime_type: "image/png".into(),
            base64_data: "YQ==".into(),
        };
        let input = turn_input("图中有几盏灯？".into(), &[image]);
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["text"], "图中有几盏灯？");
        assert_eq!(input[1]["url"], "data:image/png;base64,YQ==");
    }
}
