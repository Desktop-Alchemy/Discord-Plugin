use crate::calls::Call;
use anyhow::{Context, Result};
use base64::Engine;
use serde::Serialize;
use std::fmt::Write;
use std::sync::{Arc, OnceLock};
use uuid::Uuid;

const ICON_LOGO: &[u8] = include_bytes!("../package/icons/discord-logo-white.png");
const ICON_PEER: &[u8] = include_bytes!("../package/icons/call-avatar.png");
const ICON_VOICE: &[u8] = include_bytes!("../package/icons/voice-channel.png");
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
            avatar: call.avatar.clone(),
            left: call.peer_left,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Voice {
    pub mute: bool,
    pub deaf: bool,
    pub ptt_mode: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub locale: Locale,
    pub status: &'static str,
    pub channel: Option<String>,
    pub voice: Option<Voice>,
    pub peer: Option<Peer>,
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
    let labels = view.locale;
    artwork.card(1, "#5865f2");
    artwork.icon(1, ICON_LOGO, 44, 10);

    match (&view.peer, &view.channel, &view.voice) {
        (Some(peer), _, _) => {
            artwork.card(6, "#272d45");
            artwork.icon(6, peer.avatar.as_deref().unwrap_or(ICON_PEER), 54, 5);
            artwork.card(7, "#272d45");
            artwork.name(7, &peer.name);
            artwork.card(8, "#272d45");
            let status = if peer.left {
                labels.text("Peer left", "对方已离开")
            } else {
                labels.text("In call", "通话中")
            };
            artwork.text(8, 36, 11, "#ebedff", status);
            if view.voice.is_some() {
                artwork.control(
                    10,
                    "hang_up",
                    ICON_HANG_UP,
                    labels.text("Hang up", "挂断"),
                    "#8d3247",
                );
            }
        }
        (None, Some(channel), Some(_)) => {
            artwork.card(6, "#272d45");
            artwork.icon(6, ICON_VOICE, 36, 14);
            artwork.card(7, "#272d45");
            artwork.name(7, channel);
            artwork.text(8, 36, 11, "#bcbef6", labels.text("Voice", "语音频道"));
        }
        (_, _, voice) => {
            artwork.text(7, 32, 12, "#eef0ff", "Discord");
            let status = match (voice, view.status) {
                (Some(_), _) => labels.text("Ready", "就绪"),
                (None, "Unauthorized" | "Reauthorize") => labels.text("Authorize", "请授权"),
                (None, "Authorizing" | "Refreshing") => labels.text("Connecting", "连接中"),
                (None, _) => labels.text("Offline", "离线"),
            };
            artwork.text(7, 49, 9, "#bbbef8", status);
        }
    }

    if let Some(voice) = view.voice {
        let mic = if voice.mute { ICON_MIC_OFF } else { ICON_MIC };
        let mic_label = if voice.mute {
            labels.text("Muted", "已静音")
        } else {
            labels.text("Mute", "静音")
        };
        artwork.control(12, "mute", mic, mic_label, "#343a5b");
        let ptt_available = voice.ptt_mode && !voice.mute && !voice.deaf;
        let ptt_label = if ptt_available {
            labels.text("PTT", "按住说话")
        } else if voice.ptt_mode {
            labels.text("Muted", "已静音")
        } else {
            labels.text("Set PTT", "切换按键说话")
        };
        if ptt_available {
            artwork.control(13, "ptt", ICON_PTT, ptt_label, "#414884");
        } else {
            artwork.card(13, "#292e43");
            artwork.icon(13, ICON_PTT, 32, 8);
            artwork.text(13, 49, 9, "#ebedff", ptt_label);
        }
        let audio = if voice.deaf {
            ICON_AUDIO_OFF
        } else {
            ICON_AUDIO
        };
        let audio_label = if voice.deaf {
            labels.text("Deafened", "耳机静音")
        } else {
            labels.text("Deafen", "耳机")
        };
        artwork.control(14, "deafen", audio, audio_label, "#343a5b");
    }

    artwork.finish(scale)
}

struct Artwork {
    svg: String,
    actions: Vec<Action>,
}

impl Artwork {
    fn new() -> Self {
        let svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="{WIDTH}" height="{HEIGHT}"><rect width="{WIDTH}" height="{HEIGHT}" fill="#151a28"/>"##,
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
            r#"<rect x="{}" y="{}" width="58" height="58" rx="10" fill="{color}"/>"#,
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

    fn name(&mut self, key: u8, name: &str) {
        let first: String = name.chars().take(6).collect();
        let mut suffix = name.chars().skip(6);
        let mut second: String = suffix.by_ref().take(5).collect();
        if let Some(last) = suffix.next() {
            second.push(if suffix.next().is_some() { '…' } else { last });
        }
        if second.trim().is_empty() {
            self.text(key, 36, 9, "#f4f5ff", &first);
        } else {
            self.text(key, 28, 9, "#f4f5ff", &first);
            self.text(key, 41, 9, "#f4f5ff", &second);
        }
    }

    fn control(&mut self, key: u8, action_id: &'static str, png: &[u8], label: &str, fill: &str) {
        self.card(key, fill);
        self.icon(key, png, 34, 7);
        self.text(key, 51, 10, "#f4f5ff", label);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_pairs_visual_state_and_actions() {
        let mut view = View {
            locale: Locale::Chinese,
            status: "Authorized",
            channel: Some("语音频道".into()),
            voice: Some(Voice {
                mute: false,
                deaf: false,
                ptt_mode: true,
            }),
            peer: None,
        };
        let idle = render(&view, 1).unwrap();
        assert!(idle
            .actions
            .iter()
            .all(|action| action.action_id != "hang_up"));
        view.peer = Some(Peer {
            event: Uuid::new_v4(),
            name: "name<&>".into(),
            avatar: None,
            left: false,
        });
        let active = render(&view, 1).unwrap();
        assert!(active
            .actions
            .iter()
            .any(|action| action.action_id == "hang_up" && action.key == 10));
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
    }
}
