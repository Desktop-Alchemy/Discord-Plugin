use crate::calls::{Call, Room, RoomKind, SelectedVoice};
use crate::desktop::Presence;
use anyhow::{Context, Result};
use base64::Engine;
use serde::Serialize;
use std::fmt::Write;
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

const ICON_LOGO: &[u8] = include_bytes!("../package/icons/discord-logo-white.png");
const ICON_PEER: &[u8] = include_bytes!("../package/icons/call-avatar.png");
const ICON_CHAT: &[u8] = include_bytes!("../package/icons/text-channel.png");
const ICON_CALL: &[u8] = include_bytes!("../package/icons/phone.png");
const ICON_CONNECTION: &[u8] = include_bytes!("../package/icons/connection.png");
const ICON_MIC: &[u8] = include_bytes!("../package/icons/microphone.png");
const ICON_MIC_OFF: &[u8] = include_bytes!("../package/icons/microphone-muted.png");
const ICON_PTT: &[u8] = include_bytes!("../package/icons/push-to-talk.png");
const ICON_AUDIO: &[u8] = include_bytes!("../package/icons/headphones.png");
const ICON_AUDIO_OFF: &[u8] = include_bytes!("../package/icons/deafen.png");
const ICON_HANG_UP: &[u8] = include_bytes!("../package/icons/phone-disconnect.png");

pub(crate) const WIDTH: u32 = 320;
pub(crate) const HEIGHT: u32 = 192;
pub(crate) const HD_SCALE: u32 = 2;
const CANVAS_LIMIT: usize = 320 * 1024;
const TILE: u32 = 64;
const FONT: &str = "Microsoft YaHei UI,Microsoft YaHei,Segoe UI,Arial,sans-serif";
const PANEL: &str = "#212741";
const FEATURE: &str = "#303965";
const INACTIVE: &str = "#222537";
const TEXT: &str = "#f5f6ff";
const HINT: &str = "#c1c9f4";
const GREEN: &str = "#8df0c1";
const AMBER: &str = "#ffce8c";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Locale {
    #[default]
    English,
    Chinese,
}

impl Locale {
    pub(crate) fn from_tag(tag: &str) -> Self {
        if tag.starts_with("zh") {
            Self::Chinese
        } else {
            Self::English
        }
    }

    fn text(self, english: &'static str, chinese: &'static str) -> &'static str {
        match self {
            Self::English => english,
            Self::Chinese => chinese,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub event: Uuid,
    pub name: String,
    pub avatar: Option<Arc<[u8]>>,
    pub left: bool,
}

impl From<&Call> for Peer {
    fn from(call: &Call) -> Self {
        Self {
            event: call.session,
            name: call.name.clone(),
            avatar: call.avatar.image.clone(),
            left: call.peer_left,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Account {
    pub avatar: Option<Arc<[u8]>>,
    pub presence: Option<Presence>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputMode {
    Activity,
    PushToTalk,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Voice {
    pub mute: bool,
    pub deaf: bool,
    pub mode: InputMode,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Ring {
    pub event: Uuid,
    pub name: Option<String>,
    pub avatar: Option<Arc<[u8]>>,
    pub feedback: Option<RingFeedback>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RingFeedback {
    Answering,
    AnswerFailed,
    DeclineFailed,
    OpenFailed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alerts {
    Available,
    Authorizing,
    Failed,
    Enabled,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub locale: Locale,
    pub status: &'static str,
    pub account: Option<Account>,
    pub selected_voice: SelectedVoice,
    pub voice: Option<Voice>,
    pub peer: Option<Peer>,
    pub ring: Option<Ring>,
    pub alerts: Alerts,
    pub voice_target: Option<Uuid>,
}

#[derive(Debug, PartialEq, Serialize)]
pub(crate) struct Action {
    key: u8,
    action_id: &'static str,
}

pub(crate) struct Canvas {
    pub png: String,
    pub actions: Vec<Action>,
}

pub(crate) fn render(view: &View, scale: u32) -> Result<Canvas> {
    let mut artwork = Artwork::new();
    artwork.control(1, "open_app", ICON_LOGO, "Discord", "#4754cf");
    if let Some(voice) = view.voice {
        let locale = view.locale;
        if let Some(account) = &view.account {
            artwork.avatar(6, account.avatar.as_deref());
            if let Some(presence) = account.presence {
                artwork.presence_badge(6, presence);
            }
        }
        if let Some(ring) = &view.ring {
            incoming_call(&mut artwork, ring, locale);
        } else {
            let [context, detail, member, leave] = [7, 8, 9, 10];
            match &view.selected_voice {
                SelectedVoice::Idle => {}
                SelectedVoice::Unknown => {
                    artwork.lines(
                        context,
                        &[
                            locale.text("Channel", "频道信息"),
                            locale.text("unavailable", "暂不可用"),
                        ],
                    );
                }
                SelectedVoice::Private { roster_known } => {
                    private_call(
                        &mut artwork,
                        [context, detail],
                        view.peer.as_ref(),
                        *roster_known,
                        locale,
                    );
                    if view.voice_target.is_some() {
                        artwork.control(
                            leave,
                            "hang_up",
                            ICON_HANG_UP,
                            locale.text("Hang up", "挂断"),
                            "#862f46",
                        );
                    }
                }
                SelectedVoice::Room(room) => {
                    room_details(&mut artwork, [context, detail, member], room, locale);
                    if view.voice_target.is_some() {
                        artwork.control(
                            leave,
                            "hang_up",
                            ICON_HANG_UP,
                            locale.text("Leave voice", "离开语音"),
                            "#862f46",
                        );
                    }
                }
            }
        }
        voice_controls(&mut artwork, voice, locale);
        if view.ring.is_none() {
            match view.alerts {
                Alerts::Available => artwork.control(
                    5,
                    "enable_alerts",
                    ICON_CALL,
                    locale.text("Enable alerts", "启用来电提示"),
                    FEATURE,
                ),
                Alerts::Authorizing => artwork.icon_tile(
                    5,
                    ICON_CALL,
                    locale.text("Approve in app", "请在应用确认"),
                    INACTIVE,
                    HINT,
                ),
                Alerts::Failed => artwork.control(
                    5,
                    "enable_alerts",
                    ICON_CALL,
                    locale.text("Retry alerts", "重试来电授权"),
                    PANEL,
                ),
                Alerts::Enabled => {}
            }
        }
    } else {
        connection_help(&mut artwork, view.status, view.locale);
    }

    artwork.finish(scale)
}

fn incoming_call(art: &mut Artwork, ring: &Ring, locale: Locale) {
    art.avatar(7, ring.avatar.as_deref());
    let label = match ring.feedback {
        Some(RingFeedback::Answering) => locale.text("Answering", "接听中"),
        Some(RingFeedback::AnswerFailed) => locale.text("Answer failed", "接听失败"),
        Some(RingFeedback::DeclineFailed) => locale.text("Decline failed", "拒接失败"),
        Some(RingFeedback::OpenFailed) => locale.text("Open failed", "打开失败"),
        None => locale.text("Incoming", "来电"),
    };
    art.detail(
        8,
        label,
        ring.name
            .as_deref()
            .unwrap_or(locale.text("Unknown", "未知")),
        HINT,
    );
    if ring.feedback != Some(RingFeedback::Answering) {
        art.control(
            9,
            "answer_call",
            ICON_CALL,
            locale.text("Answer", "接听"),
            "#216449",
        );
        art.control(
            10,
            "decline_call",
            ICON_HANG_UP,
            locale.text("Decline", "拒绝"),
            "#862f46",
        );
    }
    art.control(
        5,
        "open_discord",
        ICON_CHAT,
        locale.text("Open DM", "打开私聊"),
        FEATURE,
    );
}

fn private_call(
    art: &mut Artwork,
    [identity, detail]: [u8; 2],
    peer: Option<&Peer>,
    roster_known: bool,
    locale: Locale,
) {
    if let Some(peer) = peer {
        art.avatar(identity, peer.avatar.as_deref());
        let (label, color) = if peer.left {
            (locale.text("Peer left", "对方已离开"), AMBER)
        } else {
            (locale.text("In call", "通话中"), GREEN)
        };
        art.detail(detail, label, &peer.name, color);
    } else if roster_known {
        art.lines(
            identity,
            &[
                locale.text("Peer hasn't", "对方尚未"),
                locale.text("joined", "加入通话"),
            ],
        );
    } else {
        art.lines(
            identity,
            &[
                locale.text("Peer info", "对方信息"),
                locale.text("unavailable", "暂不可用"),
            ],
        );
    }
}

fn room_details(art: &mut Artwork, [channel, first, second]: [u8; 3], room: &Room, locale: Locale) {
    let kind = match room.kind {
        RoomKind::Voice => locale.text("Voice", "语音"),
        RoomKind::Group => locale.text("Group", "群组"),
        RoomKind::Stage => locale.text("Stage", "舞台"),
    };
    let count = room
        .count
        .filter(|count| *count > 1)
        .map(|count| format!("{kind} · {count}{}", locale.text("", " 人")));
    art.detail(
        channel,
        count.as_deref().unwrap_or(kind),
        room.name
            .as_deref()
            .unwrap_or(locale.text("Unnamed", "未命名")),
        HINT,
    );
    for (key, member) in [first, second].into_iter().zip(&room.members) {
        let (label, color) = if member.muted {
            (locale.text("Muted", "已静音"), AMBER)
        } else {
            (locale.text("Member", "成员"), HINT)
        };
        art.detail(key, label, &member.name, color);
    }
}

fn voice_controls(art: &mut Artwork, voice: Voice, locale: Locale) {
    let (mic, label, fill) = match (voice.mute, voice.deaf) {
        (true, _) => (ICON_MIC_OFF, locale.text("Unmute", "取消静音"), "#8a453b"),
        (false, true) => (ICON_MIC_OFF, locale.text("Muted", "麦克风静音"), PANEL),
        (false, false) => (ICON_MIC, locale.text("Mute", "静音"), FEATURE),
    };
    art.control(12, "mute", mic, label, fill);
    if voice.mode == InputMode::PushToTalk && !voice.mute && !voice.deaf {
        art.control(
            13,
            "ptt",
            ICON_PTT,
            locale.text("Hold to talk", "按住说话"),
            "#4857b7",
        );
    } else if voice.mode == InputMode::PushToTalk {
        art.icon_tile(
            13,
            ICON_PTT,
            locale.text("PTT muted", "说话已静音"),
            INACTIVE,
            HINT,
        );
    }
    if voice.deaf {
        art.control(
            14,
            "deafen",
            ICON_AUDIO_OFF,
            locale.text("Undeafen", "恢复收听"),
            "#8a453b",
        );
    } else {
        art.control(
            14,
            "deafen",
            ICON_AUDIO,
            locale.text("Deafen", "关闭收听"),
            FEATURE,
        );
    }
}

fn connection_help(art: &mut Artwork, status: &str, locale: Locale) {
    let (status, color, first, second) = match status {
        "Authorizing" => (
            locale.text("Connecting", "连接中"),
            HINT,
            [locale.text("Approve in", "请在"), "Discord"],
            [
                locale.text("Desktop", "桌面端确认"),
                locale.text("prompt", ""),
            ],
        ),
        "Refreshing" => (
            locale.text("Connecting", "连接中"),
            HINT,
            [
                locale.text("Restoring", "正在恢复"),
                locale.text("connection", "连接"),
            ],
            ["", ""],
        ),
        "Revoking" => (
            locale.text("Revoking", "正在解绑"),
            HINT,
            [
                locale.text("Removing", "正在撤销"),
                locale.text("access", "授权"),
            ],
            ["", ""],
        ),
        "Revoke failed" => (
            locale.text("Revoke failed", "解绑失败"),
            AMBER,
            [
                locale.text("Retrying", "正在重试"),
                locale.text("revocation", "撤销授权"),
            ],
            ["", ""],
        ),
        "Storage error" => (
            locale.text("Save failed", "保存失败"),
            AMBER,
            [
                locale.text("Credential", "凭据存储"),
                locale.text("storage", "出错"),
            ],
            ["", ""],
        ),
        "Unauthorized" | "Reauthorize" | "Authorization failed" => (
            if status == "Authorization failed" {
                locale.text("Auth failed", "授权失败")
            } else {
                locale.text("Authorize", "请授权")
            },
            AMBER,
            [locale.text("Extensions", "扩展"), "Discord"],
            [locale.text("Authorize", "授权"), "Discord"],
        ),
        _ => (
            locale.text("Offline", "离线"),
            AMBER,
            [locale.text("Open", "打开"), "Discord"],
            [locale.text("Desktop", "桌面客户端"), locale.text("app", "")],
        ),
    };
    art.indicator(5, status, color);
    art.icon_tile(
        7,
        ICON_CONNECTION,
        locale.text("Connection", "连接状态"),
        FEATURE,
        TEXT,
    );
    art.lines(8, &first);
    if !second[0].is_empty() {
        art.lines(9, &second);
    }
}

struct Artwork {
    svg: String,
    actions: Vec<Action>,
}

impl Artwork {
    fn new() -> Self {
        let svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{WIDTH}" height="{HEIGHT}"><rect width="{WIDTH}" height="{HEIGHT}" fill="#121627"/>"##,
        );
        Self {
            svg,
            actions: Vec::new(),
        }
    }

    fn key_origin(key: u8) -> (u32, u32) {
        let index = u32::from(key - 1);
        ((index % 5) * TILE, (index / 5) * TILE)
    }

    fn card(&mut self, key: u8, color: &str) {
        let (x, y) = Self::key_origin(key);
        let _ = write!(
            self.svg,
            r#"<rect x="{}" y="{}" width="58" height="58" rx="8" fill="{color}"/>"#,
            x + 3,
            y + 3
        );
    }

    fn icon(&mut self, key: u8, png: &[u8], size: u32, top: u32) {
        let (x, y) = Self::key_origin(key);
        let png = base64::engine::general_purpose::STANDARD.encode(png);
        let _ = write!(
            self.svg,
            r#"<image x="{}" y="{}" width="{size}" height="{size}" xlink:href="data:image/png;base64,{png}"/>"#,
            x + (TILE - size) / 2,
            y + top
        );
    }

    fn text(&mut self, key: u8, top: u32, size: u32, color: &str, label: &str) {
        let (x, y) = Self::key_origin(key);
        let escaped = label
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        let _ = write!(
            self.svg,
            r#"<text x="{}" y="{}" text-anchor="middle" font-family="{FONT}" font-size="{size}" font-weight="600" fill="{color}">{escaped}</text>"#,
            x + TILE / 2,
            y + top
        );
    }

    fn circle(&mut self, key: u8, y: u32, radius: u32, color: &str) {
        self.circle_at(key, 32, y, radius, color);
    }

    fn circle_at(&mut self, key: u8, left: u32, top: u32, radius: u32, color: &str) {
        let (x, y) = Self::key_origin(key);
        let _ = write!(
            self.svg,
            r#"<circle cx="{}" cy="{}" r="{radius}" fill="{color}"/>"#,
            x + left,
            y + top
        );
    }

    fn presence_badge(&mut self, key: u8, presence: Presence) {
        const BASE: &str = "#121627";
        let (x, y) = Self::key_origin(key);
        self.circle_at(key, 50, 50, 11, BASE);
        match presence {
            Presence::Online => self.circle_at(key, 50, 50, 8, "#48bf91"),
            Presence::Idle => {
                let _ = write!(
                    self.svg,
                    r##"<path d="M15 1 A11 11 0 1 1 1 15 A10 10 0 0 0 15 1 Z" transform="translate({} {}) scale(0.727273)" fill="#ffca6a"/>"##,
                    x + 42,
                    y + 42,
                );
            }
            Presence::Dnd => {
                self.circle_at(key, 50, 50, 8, "#ff6574");
                let _ = write!(
                    self.svg,
                    r#"<rect x="{}" y="{}" width="10" height="2" rx="1" fill="{BASE}"/>"#,
                    x + 45,
                    y + 49,
                );
            }
            Presence::Invisible => {
                self.circle_at(key, 50, 50, 8, "#929bad");
                self.circle_at(key, 50, 50, 5, BASE);
            }
        }
    }

    fn avatar(&mut self, key: u8, avatar: Option<&[u8]>) {
        self.card(key, PANEL);
        self.circle(key, 32, 25, FEATURE);
        if let Some(avatar) = avatar {
            let (x, y) = Self::key_origin(key);
            let _ = write!(
                self.svg,
                r#"<defs><clipPath id="avatar{key}"><circle cx="{}" cy="{}" r="24"/></clipPath></defs><g clip-path="url(#avatar{key})">"#,
                x + TILE / 2,
                y + TILE / 2,
            );
            self.icon(key, avatar, 48, 8);
            self.svg.push_str("</g>");
        } else {
            self.icon(key, ICON_PEER, 34, 15);
        }
    }

    fn indicator(&mut self, key: u8, label: &str, color: &str) {
        self.card(key, PANEL);
        self.circle(key, 20, 4, color);
        self.text(key, 43, 9, color, label);
    }

    fn lines(&mut self, key: u8, labels: &[&str; 2]) {
        self.card(key, PANEL);
        if labels[1].is_empty() {
            self.text(key, 36, 10, TEXT, labels[0]);
        } else {
            self.text(key, 29, 10, TEXT, labels[0]);
            self.text(key, 43, 10, TEXT, labels[1]);
        }
    }

    fn detail(&mut self, key: u8, label: &str, value: &str, color: &str) {
        let (first, second) = wrap_value(value);
        self.detail_lines(key, label, first, &second, color);
    }

    fn detail_lines(&mut self, key: u8, label: &str, first: &str, second: &str, color: &str) {
        if label.is_empty() {
            self.lines(key, &[first, second]);
            return;
        }
        self.card(key, PANEL);
        self.text(key, 18, 8, color, label);
        let (x, y) = Self::key_origin(key);
        let _ = write!(
            self.svg,
            r#"<defs><clipPath id="value{key}"><rect x="{}" y="{}" width="56" height="36"/></clipPath></defs><g clip-path="url(#value{key})">"#,
            x + 4,
            y + 21
        );
        if second.is_empty() {
            self.text(key, 40, 10, TEXT, first);
        } else {
            self.text(key, 34, 10, TEXT, first);
            self.text(key, 47, 10, TEXT, second);
        }
        self.svg.push_str("</g>");
    }

    fn icon_tile(&mut self, key: u8, png: &[u8], label: &str, fill: &str, color: &str) {
        self.card(key, fill);
        self.icon(key, png, 34, 7);
        self.text(key, 51, 9, color, label);
    }

    fn control(&mut self, key: u8, action_id: &'static str, png: &[u8], label: &str, fill: &str) {
        self.icon_tile(key, png, label, fill, TEXT);
        self.actions.push(Action { key, action_id });
    }

    fn finish(mut self, scale: u32) -> Result<Canvas> {
        static OPTIONS: OnceLock<resvg::usvg::Options<'static>> = OnceLock::new();
        let options = OPTIONS.get_or_init(|| {
            let mut options = resvg::usvg::Options::default();
            options.fontdb_mut().load_system_fonts();
            options
        });
        self.svg.push_str("</svg>");
        let tree = resvg::usvg::Tree::from_str(&self.svg, options)?;
        let mut pixels = resvg::tiny_skia::Pixmap::new(WIDTH * scale, HEIGHT * scale)
            .context("Could not allocate Discord canvas")?;
        let scale = scale as f32;
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::from_scale(scale, scale),
            &mut pixels.as_mut(),
        );
        let png = pixels.encode_png()?;
        anyhow::ensure!(
            png.len() <= CANVAS_LIMIT,
            "Discord canvas exceeds the host limit"
        );
        Ok(Canvas {
            png: base64::engine::general_purpose::STANDARD.encode(&png),
            actions: self.actions,
        })
    }
}

fn wrap_value(value: &str) -> (&str, String) {
    // Keep each line inside a 64px key, including when a character uses a fallback font.
    fn width(c: char) -> u8 {
        match c {
            ' ' | 'i' | 'l' | 'I' | '.' | '\'' | ':' | '!' | '|' => 3,
            'M' | 'W' | 'm' | 'w' | '@' => 9,
            'A'..='Z' => 7,
            c if c.is_ascii() => 6,
            _ => 10,
        }
    }

    fn fit(value: &str, budget: u8) -> usize {
        let mut used = 0;
        for (i, c) in value.char_indices() {
            used += width(c);
            if used > budget {
                return i;
            }
        }
        value.len()
    }

    let end = fit(value, 54);
    if end == value.len() {
        return (value, String::new());
    }
    let first_end = if value[end..].starts_with(char::is_whitespace) {
        end
    } else {
        value[..end]
            .char_indices()
            .rev()
            .find_map(|(i, c)| match c {
                c if c.is_whitespace() && i > 0 => Some(i),
                '.' | '_' | '-' => Some(i + c.len_utf8()),
                _ => None,
            })
            .unwrap_or(end)
    };
    let rest = value[first_end..].trim_start();
    if fit(rest, 54) == rest.len() {
        (value[..first_end].trim_end(), rest.into())
    } else {
        let second_end = fit(rest, 43);
        (
            value[..first_end].trim_end(),
            format!("{}…", rest[..second_end].trim_end()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_pairs_visual_state_and_actions() {
        let mut view = View {
            locale: Locale::Chinese,
            status: "Authorized",
            account: Some(Account {
                avatar: Some(Arc::from(ICON_LOGO)),
                presence: None,
            }),
            selected_voice: SelectedVoice::Idle,
            voice: Some(Voice {
                mute: false,
                deaf: false,
                mode: InputMode::Activity,
            }),
            peer: None,
            ring: None,
            alerts: Alerts::Enabled,
            voice_target: None,
        };
        let idle = render(&view, 1).unwrap();
        let mut badges = std::collections::HashSet::new();
        for status in [
            Presence::Online,
            Presence::Idle,
            Presence::Dnd,
            Presence::Invisible,
        ] {
            view.account.as_mut().unwrap().presence = Some(status);
            let badged = render(&view, 1).unwrap();
            assert_eq!(badged.actions, idle.actions);
            assert_ne!(badged.png, idle.png);
            assert!(badges.insert(badged.png));
        }
        view.account.as_mut().unwrap().presence = None;
        let discord_shortcut = Action {
            key: 1,
            action_id: "open_app",
        };
        assert!(idle.actions.contains(&discord_shortcut));
        view.account.as_mut().unwrap().avatar = None;
        assert_ne!(render(&view, 1).unwrap().png, idle.png);

        view.alerts = Alerts::Available;
        let setup = render(&view, 1).unwrap();
        assert!(setup.actions.contains(&Action {
            key: 5,
            action_id: "enable_alerts"
        }));
        view.alerts = Alerts::Enabled;
        view.ring = Some(Ring {
            event: Uuid::new_v4(),
            name: Some("来电测试".into()),
            avatar: None,
            feedback: None,
        });
        let ringing = render(&view, HD_SCALE).unwrap();
        assert!(ringing.actions.contains(&discord_shortcut));
        assert!(ringing.actions.contains(&Action {
            key: 5,
            action_id: "open_discord"
        }));
        assert!(ringing
            .actions
            .iter()
            .all(|action| action.action_id != "hang_up"));
        assert!(ringing.actions.contains(&Action {
            key: 9,
            action_id: "answer_call"
        }));
        assert!(ringing.actions.contains(&Action {
            key: 10,
            action_id: "decline_call"
        }));
        view.ring = None;
        view.selected_voice = SelectedVoice::Private { roster_known: true };
        assert_eq!(render(&view, 1).unwrap().actions, idle.actions);
        view.voice.as_mut().unwrap().mode = InputMode::PushToTalk;
        view.peer = Some(Peer {
            event: Uuid::new_v4(),
            name: "name<&>".into(),
            avatar: None,
            left: false,
        });
        view.voice_target = Some(Uuid::new_v4());
        let active = render(&view, 1).unwrap();
        assert_eq!(
            active.actions,
            [
                discord_shortcut,
                Action {
                    key: 10,
                    action_id: "hang_up"
                },
                Action {
                    key: 12,
                    action_id: "mute"
                },
                Action {
                    key: 13,
                    action_id: "ptt"
                },
                Action {
                    key: 14,
                    action_id: "deafen"
                },
            ]
        );
        let png = base64::engine::general_purpose::STANDARD
            .decode(&active.png)
            .unwrap();
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (320, 192));
        assert_ne!(idle.png, active.png);

        let hd = render(&view, HD_SCALE).unwrap();
        let png = base64::engine::general_purpose::STANDARD
            .decode(&hd.png)
            .unwrap();
        let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (640, 384));
        assert_eq!(hd.actions, active.actions);

        view.voice.as_mut().unwrap().deaf = true;
        assert!(render(&view, HD_SCALE)
            .unwrap()
            .actions
            .iter()
            .all(|action| action.action_id != "ptt"));
        view.voice = None;
        view.status = "Offline";
        assert_eq!(
            render(&view, HD_SCALE).unwrap().actions,
            [Action {
                key: 1,
                action_id: "open_app"
            }]
        );
    }
}
