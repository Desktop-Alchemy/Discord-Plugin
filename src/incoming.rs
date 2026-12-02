use crate::{
    calls::{avatar_url, clean_label, Avatar, Call},
    page::{Ring, RingFeedback},
};
use alchemy_discord_plugin::rpc::{IncomingCall, Rpc};
use anyhow::Result;
use std::{collections::VecDeque, time::Duration};
use tokio::net::windows::named_pipe::NamedPipeClient;
use uuid::Uuid;

const TIMEOUT: Duration = Duration::from_secs(45);
const CHECK_TIMEOUT: Duration = Duration::from_millis(800);
const SEEN_LIMIT: usize = 32;
type Discord = Rpc<NamedPipeClient>;

#[derive(Default)]
pub(crate) struct Incoming {
    active: Option<Ringing>,
    seen: VecDeque<String>,
    feedback: Option<RingFeedback>,
}

struct Ringing {
    event: Uuid,
    notification: IncomingCall,
    name: Option<String>,
    avatar: Avatar,
}

impl Incoming {
    pub fn clear(&mut self) {
        self.active = None;
        self.feedback = None;
    }

    pub fn has_alert(&self) -> bool {
        self.active.is_some()
    }

    pub fn keep_for_selected_channel(&mut self, channel: &str) {
        if self
            .active
            .as_ref()
            .is_some_and(|ring| ring.notification.channel != channel)
        {
            self.clear();
        }
    }

    pub async fn observe(&mut self, discord: &mut Discord, notification: IncomingCall) {
        if notification.received_at.elapsed() >= TIMEOUT
            || self.seen.contains(&notification.message)
        {
            return;
        }
        if self.seen.len() == SEEN_LIMIT {
            self.seen.pop_front();
        }
        self.seen.push_back(notification.message.clone());
        if !discord
            .confirm_incoming_call(&notification, CHECK_TIMEOUT)
            .await
            .unwrap_or(false)
        {
            return;
        }
        let user = &notification.author;
        let name = clean_label(user.global_name.as_deref())
            .or_else(|| clean_label(user.username.as_deref()));
        let mut avatar = Avatar::default();
        avatar.set_url(avatar_url(
            &user.id,
            user.avatar.as_deref(),
            user.discriminator.as_deref(),
        ));
        self.feedback = None;
        self.active = Some(Ringing {
            event: Uuid::new_v4(),
            notification,
            name,
            avatar,
        });
    }

    pub fn hand_off(&mut self, call: &mut Call) {
        if let Some(ring) = self.active.as_ref().filter(|ring| {
            ring.notification.received_at.elapsed() < TIMEOUT
                && ring.notification.channel == call.channel
                && ring.notification.author.id == call.peer_id
        }) {
            call.session = ring.event;
        }
        self.clear();
    }

    pub async fn recheck(&mut self, discord: &mut Discord) {
        if let Some(ring) = &self.active {
            if ring.notification.received_at.elapsed() >= TIMEOUT
                || !discord
                    .confirm_incoming_call(&ring.notification, CHECK_TIMEOUT)
                    .await
                    .unwrap_or(false)
            {
                self.clear();
            }
        }
    }

    pub async fn view(&mut self) -> Option<Ring> {
        let ring = self.active.as_mut()?;
        ring.avatar.collect().await;
        Some(Ring {
            event: ring.event,
            name: ring.name.clone(),
            avatar: ring.avatar.image.clone(),
            feedback: self.feedback,
        })
    }

    pub async fn open(&mut self, discord: &mut Discord, event: Uuid) {
        if self.active.as_ref().is_none_or(|ring| ring.event != event) {
            return;
        }
        self.recheck(discord).await;
        let Some(ring) = &self.active else {
            return;
        };
        self.feedback = open_discord(Some(&ring.notification.channel))
            .err()
            .map(|_| RingFeedback::OpenFailed);
    }

    pub async fn answer(&mut self, discord: &mut Discord, event: Uuid) {
        if self.active.as_ref().is_none_or(|ring| ring.event != event)
            || self.feedback == Some(RingFeedback::Answering)
        {
            return;
        }
        self.recheck(discord).await;
        let Some(ring) = &self.active else {
            return;
        };
        let selected = discord.selected_channel(CHECK_TIMEOUT).await;
        if !selected.is_ok_and(|channel| channel.is_null()) {
            self.feedback = Some(RingFeedback::AnswerFailed);
            return;
        }
        self.feedback = Some(
            if discord
                .join_private_call(&ring.notification.channel)
                .await
                .is_ok()
            {
                RingFeedback::Answering
            } else {
                RingFeedback::AnswerFailed
            },
        );
    }

    pub async fn decline(&mut self, discord: &mut Discord, event: Uuid, username: &str) {
        if self.active.as_ref().is_none_or(|ring| ring.event != event)
            || self.feedback == Some(RingFeedback::Answering)
        {
            return;
        }
        self.recheck(discord).await;
        let Some(ring) = &self.active else {
            return;
        };
        let Some(pid) = discord.desktop_process_id() else {
            self.feedback = Some(RingFeedback::DeclineFailed);
            return;
        };
        let channel = ring.notification.channel.clone();
        let username = username.to_owned();
        let deadline = ring.notification.received_at.into_std() + TIMEOUT;
        match tokio::task::spawn_blocking(move || {
            crate::desktop::decline(pid, &username, &channel, deadline)
        })
        .await
        {
            Ok(Ok(())) => self.clear(),
            _ => self.feedback = Some(RingFeedback::DeclineFailed),
        }
    }
}

pub(crate) fn open_discord(channel: Option<&str>) -> Result<()> {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    let uri = if let Some(channel) = channel {
        anyhow::ensure!(
            channel.bytes().all(|digit| digit.is_ascii_digit())
                && channel.parse::<u64>().is_ok_and(|id| id != 0),
            "Invalid Discord channel"
        );
        format!("discord://-/channels/@me/{channel}")
    } else {
        "discord://-/channels/@me".into()
    };
    let uri: Vec<u16> = uri.encode_utf16().chain([0]).collect();
    let status = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            uri.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    anyhow::ensure!(status as isize > 32, "Windows did not open Discord");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alchemy_discord_plugin::rpc::AuthenticatedUser;
    use tokio::time::Instant;

    #[test]
    fn connected_private_call_inherits_only_a_matching_unexpired_alert() {
        for (channel, peer, age, shared) in [
            ("123", "222", Duration::ZERO, true),
            ("124", "222", Duration::ZERO, false),
            ("123", "223", Duration::ZERO, false),
            ("123", "222", TIMEOUT + Duration::from_secs(1), false),
        ] {
            let event = Uuid::new_v4();
            let mut incoming = Incoming {
                active: Some(Ringing {
                    event,
                    notification: IncomingCall {
                        channel: "123".into(),
                        message: "456".into(),
                        author: AuthenticatedUser {
                            id: "222".into(),
                            username: None,
                            global_name: None,
                            discriminator: None,
                            avatar: None,
                        },
                        received_at: Instant::now() - age,
                    },
                    name: None,
                    avatar: Avatar::default(),
                }),
                ..Incoming::default()
            };
            let original = Uuid::new_v4();
            let mut call = Call {
                session: original,
                channel: channel.into(),
                generation: 1,
                account: "111".into(),
                peer_id: peer.into(),
                name: "Peer".into(),
                avatar: Avatar::default(),
                peer_left: false,
            };
            incoming.hand_off(&mut call);
            assert!(!incoming.has_alert());
            assert_eq!(call.session, if shared { event } else { original });
        }
    }
}
