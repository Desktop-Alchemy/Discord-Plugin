use serde_json::Value;
use std::{collections::BTreeMap, io::Cursor, sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct Calls {
    pub current: Option<Call>,
}

pub(crate) struct Call {
    pub session: Uuid,
    pub channel: String,
    pub generation: u64,
    pub account: String,
    pub peer_id: String,
    pub name: String,
    pub avatar: Avatar,
    pub peer_left: bool,
}

#[derive(Default, Clone, PartialEq, Eq)]
pub(crate) enum SelectedVoice {
    #[default]
    Unknown,
    Idle,
    Private {
        roster_known: bool,
    },
    Room(Room),
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Room {
    pub kind: RoomKind,
    pub name: Option<String>,
    pub count: Option<usize>,
    pub members: Vec<Member>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RoomKind {
    Voice,
    Group,
    Stage,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Member {
    pub name: String,
    pub muted: bool,
}

impl SelectedVoice {
    pub fn from_channel(channel: &Value, account: Option<&str>) -> Self {
        if channel.is_null() {
            return Self::Idle;
        }
        if channel["id"].as_str().is_none_or(str::is_empty) {
            return Self::Unknown;
        }
        let states = channel["voice_states"].as_array();
        let kind = match channel["type"].as_u64() {
            Some(1) => {
                return Self::Private {
                    roster_known: states.is_some() && account.is_some(),
                }
            }
            Some(3) => RoomKind::Group,
            Some(13) => RoomKind::Stage,
            _ => RoomKind::Voice,
        };
        // Keep names in a stable order across RPC polls and count each user once.
        let roster = states.map(|states| {
            states
                .iter()
                .filter_map(|state| {
                    let id = state["user"]["id"].as_str().filter(|id| !id.is_empty())?;
                    Some((id, state))
                })
                .collect::<BTreeMap<_, _>>()
        });
        let members = match (roster.as_ref(), account) {
            (Some(roster), Some(account)) => roster
                .iter()
                .filter(|(id, _)| **id != account)
                .filter_map(|(_, state)| {
                    let voice = &state["voice_state"];
                    Some(Member {
                        name: display_name(state)?,
                        muted: voice["self_mute"] == true || voice["mute"] == true,
                    })
                })
                .take(2)
                .collect(),
            _ => Vec::new(),
        };
        Self::Room(Room {
            kind,
            name: clean_label(channel["name"].as_str()),
            count: roster.as_ref().map(BTreeMap::len),
            members,
        })
    }
}

impl Calls {
    pub fn clear(&mut self) {
        self.current = None;
    }

    pub async fn update(&mut self, current: &Value, account: &str, generation: u64) {
        let Some(channel) = dm_channel(current) else {
            self.clear();
            return;
        };
        if self.current.as_ref().is_some_and(|call| {
            call.channel != channel || call.generation != generation || call.account != account
        }) {
            self.clear();
        }
        let peer = current["voice_states"].as_array().and_then(|states| {
            states.iter().find(|state| {
                state["user"]["id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty() && id != account)
            })
        });
        if let Some(peer) = peer {
            let user = &peer["user"];
            let peer_id = user["id"].as_str().expect("peer matched");
            if self
                .current
                .as_ref()
                .is_some_and(|call| call.peer_id != peer_id)
            {
                self.clear();
            }
            let name = display_name(peer).unwrap_or_else(|| "Discord".into());
            let url = avatar_url(
                peer_id,
                user["avatar"].as_str(),
                user["discriminator"].as_str(),
            );
            let call = self.current.get_or_insert_with(|| Call {
                session: Uuid::new_v4(),
                channel: channel.into(),
                generation,
                account: account.into(),
                peer_id: peer_id.into(),
                name: String::new(),
                avatar: Avatar::default(),
                peer_left: false,
            });
            call.name = name;
            call.peer_left = false;
            call.avatar.set_url(url);
        } else if current["voice_states"].is_array() {
            if let Some(call) = self.current.as_mut() {
                call.peer_left = true;
            }
        }
        if let Some(call) = self.current.as_mut() {
            call.avatar.collect().await;
        }
    }
}

#[derive(Default)]
pub(crate) struct Avatar {
    url: Option<String>,
    job: Option<JoinHandle<Option<Arc<[u8]>>>>,
    pub image: Option<Arc<[u8]>>,
}

impl Avatar {
    pub fn set_url(&mut self, url: Option<String>) {
        if self.url != url {
            self.cancel();
            self.url.clone_from(&url);
            self.image = None;
            self.job = url.map(|url| tokio::spawn(fetch_avatar(url)));
        }
    }

    pub async fn collect(&mut self) {
        if self.job.as_ref().is_some_and(|job| job.is_finished()) {
            let job = self.job.take().expect("completed avatar download");
            self.image = job.await.ok().flatten();
        }
    }

    fn cancel(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
    }
}

impl Drop for Avatar {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(crate) fn dm_channel(value: &Value) -> Option<&str> {
    (value["type"].as_u64() == Some(1))
        .then(|| value["id"].as_str())
        .flatten()
}

fn display_name(peer: &Value) -> Option<String> {
    [
        &peer["nick"],
        &peer["user"]["global_name"],
        &peer["user"]["username"],
    ]
    .into_iter()
    .find_map(|value| clean_label(value.as_str()))
}

pub(crate) fn clean_label(text: Option<&str>) -> Option<String> {
    let label: String = text?
        .trim()
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{fffe}' | '\u{ffff}'))
        .take(80)
        .collect();
    (!label.trim().is_empty()).then_some(label)
}

pub(crate) fn avatar_url(
    id: &str,
    avatar: Option<&str>,
    discriminator: Option<&str>,
) -> Option<String> {
    let id: u64 = id.parse().ok()?;
    if id == 0 {
        return None;
    }
    if let Some(avatar) = avatar {
        let hash = avatar.strip_prefix("a_").unwrap_or(avatar);
        if hash.len() != 32 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return Some(format!(
            "https://cdn.discordapp.com/avatars/{id}/{avatar}.png?size=128"
        ));
    }
    let discriminator = discriminator
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    let index = if discriminator == 0 {
        (id >> 22) % 6
    } else {
        u64::from(discriminator % 5)
    };
    Some(format!(
        "https://cdn.discordapp.com/embed/avatars/{index}.png"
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
    limits.max_image_width = Some(256);
    limits.max_image_height = Some(256);
    limits.max_alloc = Some(256 * 256 * 8);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;
    if decoded.width().max(decoded.height()) > 128 {
        data.clear();
        decoded
            .thumbnail(128, 128)
            .write_to(&mut Cursor::new(&mut data), image::ImageFormat::Png)
            .ok()?;
    }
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
            {"user":{"id":"67","global_name":"Peer","username":"Fallback","avatar":"invalid"}}
        ]});
        calls.update(&channel, "23", 1).await;
        let call = calls.current.as_ref().unwrap();
        let first = call.session;
        assert_eq!(call.name, "Peer");
        assert!(call.avatar.image.is_none());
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
        assert!(
            avatar_url("123", Some("a_b9cc80bb0334d1254e77e4e4c4118bcc"), None)
                .unwrap()
                .starts_with("https://cdn.discordapp.com/avatars/123/")
        );
        assert!(avatar_url("123", Some("../abc"), None).is_none());
        assert!(avatar_url("0", None, None).is_none());
        assert_eq!(
            avatar_url("8388608", None, Some("0")).as_deref(),
            Some("https://cdn.discordapp.com/embed/avatars/2.png")
        );
        assert_eq!(
            avatar_url("123", None, Some("0008")).as_deref(),
            Some("https://cdn.discordapp.com/embed/avatars/3.png")
        );
    }

    #[test]
    fn room_roster_is_bounded_and_uses_reported_voice_states() {
        let mut channel = json!({"id":"45","type":3,"voice_states":[
            {"user":{"id":"27","username":"Third"}},
            {"user":{"id":"23","username":"Self"}},
            {"user":{"id":"25","username":"Second"},"nick":"Room nickname","voice_state":{"self_mute":true}},
            {"user":{"id":"24","global_name":"First"}},
            {"user":{"id":"24","global_name":"First"}},
            {"user":{"username":"Unidentified"}}
        ]});
        let SelectedVoice::Room(room) = SelectedVoice::from_channel(&channel, Some("23")) else {
            panic!("expected the current group call");
        };
        assert!(room.kind == RoomKind::Group);
        assert_eq!(room.name, None);
        assert_eq!(room.count, Some(4));
        assert_eq!(room.members.len(), 2);
        assert_eq!(room.members[0].name, "First");
        assert_eq!(room.members[1].name, "Room nickname");
        assert!(room.members[1].muted);
        channel["voice_states"] = Value::Null;
        let SelectedVoice::Room(room) = SelectedVoice::from_channel(&channel, Some("23")) else {
            panic!("missing roster must retain the selected room");
        };
        assert_eq!(room.count, None);
        assert!(room.members.is_empty());
        assert!(matches!(
            SelectedVoice::from_channel(&Value::Null, Some("23")),
            SelectedVoice::Idle
        ));
    }
}
