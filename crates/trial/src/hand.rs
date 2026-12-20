//! Somebody else who works in the same account: a person at the console, or another tool. It knows
//! nothing about the core, and what it lists is the truth that the test compares with.
use kermanich_aws_empty::{HAND, follow};
use kermanich_engine_aws::{Aws, compare::tags};
use kermanich_model::Value;
use kermanich_proto::cloud::InCloud;
use serde_json::{Value as Json, json};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone)]
pub struct Hand {
    pub aws: Arc<Aws>,
    pub cloud: InCloud,
    /// Name of this test run. Everything that the hand makes carries it.
    pub run: String,
}
impl Hand {
    async fn write(&self, action: &str, body: Json) -> Result<String, String> {
        let mut j = None;
        for n in 0..8 {
            match self.aws.client.control(&self.cloud, action, body.clone()).await {
                Ok(x) => {
                    j = Some(x);
                    break;
                }
                // A lost answer must not make two things, so every request has a token.
                Err(e) if n < 7 && e.code() != "ValidationException" => {
                    tokio::time::sleep(std::time::Duration::from_secs(1 << n)).await
                }
                Err(e) => return Err(format!("{action} {body}: {e}")),
            }
        }
        let j = j.ok_or("no answer")?;
        let token = j["ProgressEvent"]["RequestToken"].clone();
        follow(&self.aws, &self.cloud, j).await.map_err(|e| format!("{action} {body}: {e}"))?;
        let last = self
            .aws
            .client
            .control(&self.cloud, "GetResourceRequestStatus", json!({"RequestToken": token}))
            .await;
        Ok(last.map_err(|e| e.to_string())?["ProgressEvent"]["Identifier"]
            .as_str()
            .unwrap_or_default()
            .to_owned())
    }
    /// Makes one thing with the mark of this run, and gives its identifier.
    pub async fn make(&self, kind: &str, mut model: Json) -> Result<String, String> {
        let c = kermanich_types::get(kind)
            .and_then(|d| d.cloud.as_deref())
            .ok_or(format!("{kind} is not installed"))?;
        if !c.tags.property.is_empty() {
            let t = &mut model[&c.tags.property];
            if c.tags.as_map {
                t[HAND] = json!(self.run);
            } else {
                let mut all = t.as_array().cloned().unwrap_or_default();
                all.push(json!({"Key": HAND, "Value": self.run}));
                *t = json!(all);
            }
        }
        let token = format!("{}-{:016x}", self.run, fastrand::u64(..));
        self.write(
            "CreateResource",
            json!({"TypeName": kind, "DesiredState": model.to_string(), "ClientToken": token}),
        )
        .await
    }
    pub async fn edit(&self, kind: &str, id: &str, patch: Json) -> Result<(), String> {
        self.write(
            "UpdateResource",
            json!({"TypeName": kind, "Identifier": id, "PatchDocument": patch.to_string()}),
        )
        .await
        .map(drop)
    }
    pub async fn erase(&self, kind: &str, id: &str) -> Result<(), String> {
        self.write("DeleteResource", json!({"TypeName": kind, "Identifier": id})).await.map(drop)
    }
    pub async fn get(&self, kind: &str, id: &str) -> Result<Option<Value>, String> {
        for n in 0..6 {
            match self.aws.get(&self.cloud, kind, id).await {
                Ok(v) => return Ok(v),
                Err(_) if n < 5 => tokio::time::sleep(std::time::Duration::from_secs(1 << n)).await,
                Err(e) => return Err(e.to_string()),
            }
        }
        Err("no answer".into())
    }
    pub async fn list(&self, kind: &str) -> Result<Vec<String>, String> {
        self.aws.list_ids(&self.cloud, kind).await.map_err(|f| f.text)
    }
    /// Everything of these kinds that carries the mark of an installation: object to identifiers.
    pub async fn marked(
        &self,
        kinds: &[&str],
        installation: &str,
    ) -> Result<BTreeMap<String, Vec<String>>, String> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for kind in kinds {
            for id in self.list(kind).await? {
                let Some(v) = self.get(kind, &id).await? else { continue };
                let t = v.get("Tags").map(tags).unwrap_or_default();
                if t.get("kermanich:installation").and_then(Value::as_text) == Some(installation) {
                    let o = t.get("kermanich:object").and_then(Value::as_text).unwrap_or("none");
                    out.entry(o.into()).or_default().push(format!("{kind} {id}"));
                }
            }
        }
        Ok(out)
    }
}
