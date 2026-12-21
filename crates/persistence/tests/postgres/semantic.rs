use super::{
    employees::{profile, setup},
    with_db, Database,
};
use ai_company_application::{
    knowledge::{Embeddings, KnowledgeStore},
    organization::Assignment,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(super) struct Model {
    pub inputs: Mutex<Vec<String>>,
    name: &'static str,
}

#[async_trait::async_trait]
impl Embeddings for Model {
    fn model(&self) -> &str {
        self.name
    }

    async fn embed(&self, inputs: &[String]) -> Option<Vec<Vec<f32>>> {
        self.inputs.lock().unwrap().extend_from_slice(inputs);
        inputs
            .iter()
            .map(|s| {
                if s == "离线" {
                    return None;
                }
                Some(if s == "零向量" {
                    vec![0., 0.]
                } else if ["夜景", "夜灯", "路灯", "台阶", "检查道路"]
                    .iter()
                    .any(|word| s.contains(word))
                {
                    vec![0.5, 0.]
                } else if s.contains("照明") {
                    vec![3., 4.]
                } else {
                    vec![0., 1.]
                })
            })
            .collect()
    }
}

#[tokio::test]
async fn semantic_search_ranks_current_personal_sources_and_reuses_vectors() {
    async fn check(db: &Database) {
        let (org, root, boss) = setup(db).await;
        let (_, staff) = org
            .hire(
                profile("员工"),
                Assignment {
                    manager_id: Some(boss),
                    ..root
                },
            )
            .await
            .unwrap();
        let employee = staff.snapshot().id;
        let question = json!({"op":"semantic_search","query":"路灯"});
        let cmd = |v: Value| serde_json::from_value(v).unwrap();
        assert_eq!(
            db.knowledge(employee, &cmd(question.clone()))
                .await
                .unwrap()["available"],
            false
        );
        let model = Arc::new(Model::default());
        let indexed = db.clone().with_embeddings(Some(model.clone()));
        let me = async |v| indexed.knowledge(employee, &cmd(v)).await.unwrap();
        assert!(indexed
            .knowledge(employee, &cmd(json!({"op":"semantic_search"})))
            .await
            .is_err());
        let node = me(json!({"op":"save_knowledge","title":"地铁灯箱",
            "content":format!("{}台阶边缘{}", "甲".repeat(390), "乙".repeat(400))}))
        .await;
        let topic = me(json!({"op":"create_topic","title":"照明"})).await;
        indexed
            .knowledge(
                boss,
                &cmd(json!({"op":"save_knowledge","title":"上级私有","content":"台阶"})),
            )
            .await
            .unwrap();
        assert_eq!(
            me(json!({"op":"search","query":"路灯"})).await["items"],
            json!([])
        );
        assert!(model.inputs.lock().unwrap().is_empty());
        let hits = me(question.clone()).await;
        assert_eq!(hits["available"], true);
        assert_eq!(hits["items"].as_array().unwrap().len(), 2);
        let first = &hits["items"][0];
        assert_eq!(first["id"], node["id"]);
        assert_eq!(first["version"], 1);
        assert!(first["excerpt"].as_str().unwrap().contains("台阶"));
        assert_eq!(hits["items"][1]["id"], topic["id"]);
        assert_eq!(hits["items"][1]["score"], 0.6);
        assert!(!model
            .inputs
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("上级私有")));
        model.inputs.lock().unwrap().clear();
        let restarted = db.clone().with_embeddings(Some(model.clone()));
        assert_eq!(
            restarted
                .knowledge(employee, &cmd(question.clone()))
                .await
                .unwrap(),
            hits
        );
        assert_eq!(*model.inputs.lock().unwrap(), ["路灯"]);
        let changed = Arc::new(Model {
            name: "v2",
            ..Default::default()
        });
        let other_model = db.clone().with_embeddings(Some(changed.clone()));
        assert_eq!(
            other_model
                .knowledge(employee, &cmd(question.clone()))
                .await
                .unwrap(),
            hits
        );
        assert!(changed.inputs.lock().unwrap().len() > 1);
        me(json!({"op":"revise_knowledge","id":node["id"],"expected":1,"title":"站台","content":"无关内容"})).await;
        me(json!({"op":"archive_knowledge","id":topic["id"],"expected":1})).await;
        assert_eq!(me(question).await["items"], json!([]));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM semantic_vectors")
            .fetch_one(db.pool())
            .await
            .unwrap();
        assert_eq!(count, 1);
        for query in ["离线", "零向量"] {
            assert_eq!(
                me(json!({"op":"semantic_search","query":query})).await["available"],
                false
            );
        }
        assert_eq!(
            me(json!({"op":"search","query":"站台"})).await["items"][0]["version"],
            2
        );
    }
    with_db(check).await;
}
