use serde_json::Value;
use std::{io::Cursor, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Calls {
    pub current: Option<Call>,
    avatar_job: Option<JoinHandle<Option<Arc<[u8]>>>>,
}

pub(crate) struct Call {
    pub session: Uuid,
    pub channel: String,
    pub generation: u64,
    pub name: String,
    avatar_path: Option<String>,
    pub avatar: Option<Arc<[u8]>>,
    pub peer_left: bool,
}

impl Calls {
    pub fn clear(&mut self) {
        self.current = None;
        self.stop_avatar();
    }

    fn stop_avatar(&mut self) {
        if let Some(job) = self.avatar_job.take() {
            job.abort();
        }
    }

    pub async fn update(&mut self, current: &Value, account: &str, generation: u64) {
        let Some(channel) = dm_channel(current) else {
            self.clear();
            return;
        };
        if self
            .current
            .as_ref()
            .is_some_and(|call| call.channel != channel || call.generation != generation)
        {
            self.clear();
        }
        let peer = current["voice_states"].as_array().and_then(|states| {
            states
                .iter()
                .find(|state| state["user"]["id"].as_str().is_some_and(|id| id != account))
        });
        if let Some(peer) = peer {
            let name = display_name(peer);
            let avatar_path = avatar_path(&peer["user"]);
            let call = self.current.get_or_insert_with(|| Call {
                session: Uuid::new_v4(),
                channel: channel.into(),
                generation,
                name: name.clone(),
                avatar_path: None,
                avatar: None,
                peer_left: false,
            });
            call.name = name;
            call.peer_left = false;
            if call.avatar_path != avatar_path {
                call.avatar_path.clone_from(&avatar_path);
                call.avatar = None;
                self.stop_avatar();
                self.avatar_job = avatar_path.map(|path| tokio::spawn(fetch_avatar(path)));
            }
        } else if current["voice_states"].is_array() {
            if let Some(call) = self.current.as_mut() {
                call.peer_left = true;
            }
        }
        if self
            .avatar_job
            .as_ref()
            .is_some_and(|job| job.is_finished())
        {
            let job = self.avatar_job.take().expect("completed avatar download");
            if let Some(call) = self.current.as_mut() {
                call.avatar = job.await.ok().flatten();
            }
        }
    }
}

impl Drop for Calls {
    fn drop(&mut self) {
        self.stop_avatar();
    }
}

pub(crate) fn dm_channel(value: &Value) -> Option<&str> {
    (value["type"].as_u64() == Some(1))
        .then(|| value["id"].as_str())
        .flatten()
}

fn display_name(peer: &Value) -> String {
    [
        &peer["nick"],
        &peer["user"]["global_name"],
        &peer["user"]["username"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .map(|name| {
        name.trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect::<String>()
    })
    .find(|name| !name.trim().is_empty())
    .unwrap_or_else(|| "Discord".into())
}

fn avatar_path(user: &Value) -> Option<String> {
    let id = user["id"].as_str()?;
    let avatar = user["avatar"].as_str()?;
    let hash = avatar.strip_prefix("a_").unwrap_or(avatar);
    if id.parse::<u64>().ok()? == 0
        || hash.len() != 32
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    Some(format!(
        "https://cdn.discordapp.com/avatars/{id}/{avatar}.png?size=128"
    ))
}

async fn fetch_avatar(url: String) -> Option<Arc<[u8]>> {
    let client = reqwest::Client::builder()
        .tls_backend_native()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .ok()?;
    let mut response = client.get(url).send().await.ok()?.error_for_status().ok()?;
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if data.len() + chunk.len() > 69_000 {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(&data), image::ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(128);
    limits.max_image_height = Some(128);
    limits.max_alloc = Some(128 * 128 * 8);
    reader.limits(limits);
    reader.decode().ok()?;
    Some(Arc::from(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn discord_call_peer_leave_and_same_channel_redial_keep_correct_identity() {
        let mut calls = Calls::default();
        let channel = json!({"id":"45","type":1,"voice_states":[
            {"user":{"id":"23","username":"Self"}},
            {"user":{"id":"67","global_name":"Peer","username":"Fallback"}}
        ]});
        calls.update(&channel, "23", 1).await;
        let call = calls.current.as_ref().unwrap();
        let first = call.session;
        assert_eq!(call.name, "Peer");
        assert!(call.avatar.is_none());
        calls
            .update(
                &json!({"id":"45","type":1,"voice_states":[{"user":{"id":"23"}}]}),
                "23",
                1,
            )
            .await;
        assert!(calls.current.as_ref().unwrap().peer_left);
        assert_eq!(calls.current.as_ref().unwrap().session, first);
        calls.update(&channel, "23", 3).await;
        assert_ne!(calls.current.as_ref().unwrap().session, first);
        calls
            .update(
                &json!({"id":"90","type":3,"voice_states":channel["voice_states"]}),
                "23",
                4,
            )
            .await;
        assert!(calls.current.is_none());
    }

    #[test]
    fn discord_call_avatar_is_restricted_to_valid_cdn_identifiers() {
        let valid = json!({"id":"123","avatar":"a_b9cc80bb0334d1254e77e4e4c4118bcc"});
        assert!(avatar_path(&valid)
            .unwrap()
            .starts_with("https://cdn.discordapp.com/avatars/123/"));
        assert!(avatar_path(&json!({"id":"123","avatar":"../abc"})).is_none());
    }
}
