use crate::page::{render, Alerts, Canvas, Locale, View, HD_SCALE};
use crate::runtime::send;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
const AUTO_RENEW: Duration = Duration::from_secs(4);

#[derive(Clone, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct PageKey {
    profile_id: String,
    page_id: String,
}

#[derive(Deserialize)]
struct Layout {
    columns: u8,
    rows: u8,
    key_width: u32,
    key_height: u32,
}

#[derive(Deserialize)]
struct Assignment {
    #[serde(flatten)]
    key: PageKey,
    template_id: String,
    auto_enter: bool,
    grant_revision: String,
    layout: Layout,
}

impl Assignment {
    fn is_discord_m18(&self) -> bool {
        self.template_id == "discord"
            && self.layout.columns == 5
            && self.layout.rows == 3
            && self.layout.key_width == 64
            && self.layout.key_height == 64
    }
}

#[derive(Deserialize)]
struct PageList {
    locale: String,
    pages: Vec<Assignment>,
}

struct Request {
    id: String,
    expires: Instant,
}

impl Request {
    fn matches(&self, id: &str) -> bool {
        self.id == id
    }
}

#[derive(Clone, Copy, Default)]
struct Presentation {
    revision: u64,
    call: Option<Uuid>,
    ring: Option<Uuid>,
    enable_alerts: bool,
    voice_target: Option<Uuid>,
}

impl Presentation {
    fn event(self) -> Option<Uuid> {
        self.call.or(self.ring)
    }
}

struct OpenRequest {
    event: Uuid,
    state: OpenState,
}

enum OpenState {
    Pending(Request),
    Accepted { renew_at: Instant },
    Dismissed,
}

struct Target {
    assignment: Assignment,
    frame: Option<Presentation>,
    pending_frame: Option<(Request, Presentation)>,
    retry_frame_at: Option<Instant>,
    automatic: Option<OpenRequest>,
}

impl Target {
    fn new(assignment: Assignment) -> Self {
        Self {
            assignment,
            frame: None,
            pending_frame: None,
            retry_frame_at: None,
            automatic: None,
        }
    }

    fn should_enter(&self, event: Uuid, now: Instant) -> bool {
        self.frame.is_some_and(|frame| frame.event() == Some(event))
            && self.automatic.as_ref().is_none_or(
                |open| matches!(open.state, OpenState::Accepted { renew_at } if now >= renew_at),
            )
    }
}

struct Latest {
    view: View,
    presentation: Presentation,
    canvas: Canvas,
}

pub(crate) struct Pages {
    supported: bool,
    canvas_scale: u32,
    locale: Locale,
    pages: BTreeMap<PageKey, Target>,
    sequence: u64,
    revision: u64,
    list: Option<Request>,
    latest: Option<Latest>,
    render_retry_at: Option<Instant>,
}

impl Pages {
    pub(crate) fn new(supported: bool, hd_canvas: bool) -> Self {
        Self {
            supported,
            canvas_scale: if hd_canvas { HD_SCALE } else { 1 },
            locale: Locale::English,
            pages: BTreeMap::new(),
            sequence: 0,
            revision: 0,
            list: None,
            latest: None,
            render_retry_at: None,
        }
    }

    pub(crate) fn has_assignments(&self) -> bool {
        !self.pages.is_empty()
    }

    pub(crate) fn poll(&mut self) -> Result<()> {
        if self.supported
            && self
                .list
                .as_ref()
                .is_none_or(|request| Instant::now() >= request.expires)
        {
            self.list = Some(request(
                &mut self.sequence,
                "dynamic_pages.list",
                json!({}),
            )?);
        }
        Ok(())
    }

    pub(crate) fn reply(&mut self, message: &Value) {
        let Some(id) = message["id"].as_str() else {
            return;
        };
        if self
            .list
            .as_ref()
            .is_some_and(|request| request.matches(id))
        {
            self.list = None;
            if let Ok(list) = serde_json::from_value::<PageList>(message["result"].clone()) {
                self.locale = Locale::from_tag(&list.locale);
                let mut previous = std::mem::take(&mut self.pages);
                self.pages = list
                    .pages
                    .into_iter()
                    .filter(Assignment::is_discord_m18)
                    .map(|assignment| {
                        let key = assignment.key.clone();
                        let auto_enter = assignment.auto_enter;
                        let target = previous
                            .remove(&key)
                            .filter(|target| {
                                target.assignment.grant_revision == assignment.grant_revision
                            })
                            .map_or_else(
                                || Target::new(assignment),
                                |mut target| {
                                    target.assignment.auto_enter = auto_enter;
                                    target
                                },
                            );
                        (key, target)
                    })
                    .collect();
                if self.pages.is_empty() {
                    self.latest = None;
                }
            }
            return;
        }
        let accepted = message["result"]["accepted"] == true;
        for target in self.pages.values_mut() {
            if target
                .pending_frame
                .as_ref()
                .is_some_and(|(request, _)| request.matches(id))
            {
                let (_, frame) = target.pending_frame.take().expect("matching pending frame");
                if accepted {
                    target.frame = Some(frame);
                    target.retry_frame_at = None;
                } else {
                    target.retry_frame_at = Some(Instant::now() + RETRY_INTERVAL);
                }
                return;
            }
            if let Some(open) = target.automatic.as_mut() {
                if matches!(&open.state, OpenState::Pending(request) if request.matches(id)) {
                    open.state = if accepted {
                        OpenState::Accepted {
                            renew_at: Instant::now() + AUTO_RENEW,
                        }
                    } else {
                        // A rejected automatic event is terminal. In particular, an event
                        // that found the device occupied cannot appear when it becomes free.
                        OpenState::Dismissed
                    };
                    return;
                }
            }
        }
    }

    pub(crate) fn sync(&mut self, mut view: View, allow_render: bool) -> Result<()> {
        if self.pages.is_empty() {
            return Ok(());
        }
        let now = Instant::now();
        view.locale = self.locale;
        let call = view.peer.as_ref().map(|peer| peer.event);
        let ring = view.ring.as_ref().map(|ring| ring.event);
        let event = call.or(ring);
        let enable_alerts = view.voice.is_some()
            && ring.is_none()
            && matches!(view.alerts, Alerts::Available | Alerts::Failed);
        let voice_target = view.voice_target.filter(|_| ring.is_none());
        if allow_render
            && self.latest.as_ref().is_none_or(|last| view != last.view)
            && self.render_retry_at.is_none_or(|retry_at| now >= retry_at)
        {
            match render(&view, self.canvas_scale) {
                Ok(canvas) => {
                    self.revision += 1;
                    self.latest = Some(Latest {
                        view,
                        presentation: Presentation {
                            revision: self.revision,
                            call,
                            ring,
                            enable_alerts,
                            voice_target,
                        },
                        canvas,
                    });
                    self.render_retry_at = None;
                }
                Err(_) => {
                    eprintln!("Could not render the Discord dynamic page");
                    self.render_retry_at = Some(now + RETRY_INTERVAL);
                }
            }
        }
        for (key, target) in &mut self.pages {
            let auto_event = event.filter(|_| target.assignment.auto_enter);
            if target
                .automatic
                .as_ref()
                .is_some_and(|open| Some(open.event) != auto_event)
            {
                let open = target.automatic.take().expect("superseded automatic entry");
                if !matches!(open.state, OpenState::Dismissed) {
                    leave(&mut self.sequence, &target.assignment, open.event)?;
                }
            }

            if target
                .pending_frame
                .as_ref()
                .is_some_and(|(request, _)| now >= request.expires)
            {
                target.pending_frame = None;
                target.retry_frame_at = Some(now + RETRY_INTERVAL);
            }
            if let Some(latest) = &self.latest {
                if allow_render
                    && latest.presentation.call == call
                    && latest.presentation.ring == ring
                    && latest.presentation.enable_alerts == enable_alerts
                    && latest.presentation.voice_target == voice_target
                    && target.pending_frame.is_none()
                    && target
                        .frame
                        .is_none_or(|sent| sent.revision != latest.presentation.revision)
                    && target.retry_frame_at.is_none_or(|retry_at| now >= retry_at)
                {
                    let presentation = latest.presentation;
                    let mut frame = json!({ "type": "canvas", "png": latest.canvas.png });
                    if self.canvas_scale == HD_SCALE {
                        frame["scale"] = json!(HD_SCALE);
                    }
                    target.pending_frame = Some((
                        request(
                            &mut self.sequence,
                            "dynamic_pages.present",
                            json!({
                                "profile_id": key.profile_id,
                                "page_id": key.page_id,
                                "grant_revision": target.assignment.grant_revision,
                                "revision": presentation.revision,
                                "frame": frame,
                                "actions": latest.canvas.actions,
                            }),
                        )?,
                        presentation,
                    ));
                }
            }

            let Some(event) = auto_event else {
                continue;
            };
            if target
                .frame
                .is_none_or(|frame| frame.event() != Some(event))
            {
                continue;
            }
            if let Some(open) = target.automatic.as_mut() {
                if matches!(&open.state, OpenState::Pending(request) if now >= request.expires) {
                    leave(&mut self.sequence, &target.assignment, event)?;
                    open.state = OpenState::Dismissed;
                }
            }
            if target.should_enter(event, now) {
                let pending = request(
                    &mut self.sequence,
                    "dynamic_pages.enter",
                    json!({
                        "profile_id": key.profile_id, "page_id": key.page_id,
                        "grant_revision": target.assignment.grant_revision, "event_id": event.to_string(),
                    }),
                )?;
                target.automatic = Some(OpenRequest {
                    event,
                    state: OpenState::Pending(pending),
                });
            }
        }
        Ok(())
    }

    pub(crate) fn voice_for_action(&self, params: &Value) -> Option<Uuid> {
        self.presentation_for_action(params)?.voice_target
    }

    pub(crate) fn can_open_app(&self, params: &Value) -> bool {
        self.presentation_for_action(params).is_some()
    }

    pub(crate) fn ring_for_action(&self, params: &Value) -> Option<Uuid> {
        self.presentation_for_action(params)?.ring
    }

    pub(crate) fn can_enable_alerts(&self, params: &Value) -> bool {
        self.presentation_for_action(params)
            .is_some_and(|frame| frame.enable_alerts)
    }

    fn presentation_for_action(&self, params: &Value) -> Option<Presentation> {
        if params["phase"] != "press" {
            return None;
        }
        let profile_id = params["profile_id"].as_str()?;
        let page_id = params["page_id"].as_str()?;
        let revision = params["revision"].as_u64()?;
        let target = self.pages.get(&PageKey {
            profile_id: profile_id.into(),
            page_id: page_id.into(),
        })?;
        target.frame.filter(|frame| frame.revision == revision)
    }
}

fn request(sequence: &mut u64, method: &str, params: Value) -> Result<Request> {
    *sequence += 1;
    let id = format!("discord-pages-{sequence}");
    send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
    Ok(Request {
        id,
        expires: Instant::now() + REQUEST_TIMEOUT,
    })
}

fn leave(sequence: &mut u64, assignment: &Assignment, event: Uuid) -> Result<()> {
    request(
        sequence,
        "dynamic_pages.leave",
        json!({
            "profile_id": assignment.key.profile_id, "page_id": assignment.key.page_id,
            "grant_revision": assignment.grant_revision, "event_id": event.to_string(),
        }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_waits_for_matching_present_acknowledgment_and_stops_after_denial() {
        let mut pages = Pages::new(true, false);
        let now = Instant::now();
        let event = Uuid::new_v4();
        let key = PageKey {
            profile_id: "a".into(),
            page_id: "p".into(),
        };
        let assignment = Assignment {
            key: key.clone(),
            template_id: "discord".into(),
            auto_enter: true,
            grant_revision: "grant".into(),
            layout: Layout {
                columns: 5,
                rows: 3,
                key_width: 64,
                key_height: 64,
            },
        };
        let mut target = Target::new(assignment);
        target.pending_frame = Some((
            Request {
                id: "present".into(),
                expires: now + REQUEST_TIMEOUT,
            },
            Presentation {
                revision: 4,
                call: Some(event),
                ring: None,
                enable_alerts: false,
                ..Presentation::default()
            },
        ));
        pages.pages.insert(key.clone(), target);

        pages.reply(&json!({"id":"unrelated","result":{"accepted":true}}));
        assert!(!pages.pages[&key].should_enter(event, now));
        pages.reply(&json!({"id":"present","result":{"accepted":true}}));
        assert!(pages.pages[&key].should_enter(event, now));
        pages.pages.get_mut(&key).unwrap().automatic = Some(OpenRequest {
            event,
            state: OpenState::Pending(Request {
                id: "enter".into(),
                expires: now + REQUEST_TIMEOUT,
            }),
        });
        pages.reply(&json!({"id":"enter","error":{"code":-32000,"message":"device busy"}}));
        assert!(!pages.pages[&key].should_enter(event, now + AUTO_RENEW));
    }

    #[test]
    fn old_frame_or_replaced_grant_cannot_hang_up_a_call() {
        let mut pages = Pages::new(true, false);
        pages.list = Some(Request {
            id: "list-1".into(),
            expires: Instant::now() + REQUEST_TIMEOUT,
        });
        let mut assignment = json!({
            "profile_id":"a","page_id":"p","template_id":"discord","auto_enter":false,
            "grant_revision":"old","layout":{"columns":5,"rows":3,"key_width":64,"key_height":64},
        });
        pages.reply(&json!({"id":"list-1","result":{"locale":"en","pages":[assignment]}}));
        let call = Uuid::new_v4();
        pages.pages.values_mut().next().unwrap().frame = Some(Presentation {
            revision: 3,
            call: Some(call),
            ring: None,
            enable_alerts: false,
            voice_target: Some(call),
            ..Presentation::default()
        });
        assert_eq!(
            pages.voice_for_action(
                &json!({"profile_id":"a","page_id":"p","revision":3,"phase":"press"})
            ),
            Some(call)
        );
        assert!(pages
            .voice_for_action(&json!({"profile_id":"a","page_id":"p","revision":2,"phase":"press"}))
            .is_none());
        pages.list = Some(Request {
            id: "list-2".into(),
            expires: Instant::now() + REQUEST_TIMEOUT,
        });
        assignment["grant_revision"] = json!("new");
        pages.reply(&json!({"id":"list-2","result":{"locale":"en","pages":[assignment]}}));
        assert!(pages
            .voice_for_action(&json!({"profile_id":"a","page_id":"p","revision":3,"phase":"press"}))
            .is_none());
    }

    #[test]
    fn ringing_and_connected_frames_share_the_lease_but_have_different_actions() {
        let mut pages = Pages::new(true, false);
        pages.list = Some(Request {
            id: "list".into(),
            expires: Instant::now() + REQUEST_TIMEOUT,
        });
        pages.reply(&json!({"id":"list","result":{"locale":"en","pages":[
            {"profile_id":"a","page_id":"p","template_id":"discord","auto_enter":true,
             "grant_revision":"grant","layout":{"columns":5,"rows":3,"key_width":64,"key_height":64}}
        ]}}));
        let event = Uuid::new_v4();
        let press =
            |revision| json!({"profile_id":"a","page_id":"p","revision":revision,"phase":"press"});
        pages.pages.values_mut().next().unwrap().frame = Some(Presentation {
            revision: 3,
            call: None,
            ring: Some(event),
            enable_alerts: false,
            ..Presentation::default()
        });
        assert_eq!(pages.ring_for_action(&press(3)), Some(event));
        assert!(pages.can_open_app(&press(3)));
        assert!(!pages.can_open_app(&press(2)));
        assert!(pages.voice_for_action(&press(3)).is_none());
        assert!(!pages.can_enable_alerts(&press(3)));
        pages.pages.values_mut().next().unwrap().frame = Some(Presentation {
            revision: 4,
            call: Some(event),
            ring: None,
            enable_alerts: false,
            voice_target: Some(event),
            ..Presentation::default()
        });
        assert!(pages.ring_for_action(&press(3)).is_none());
        assert!(pages.ring_for_action(&press(4)).is_none());
        assert_eq!(pages.voice_for_action(&press(4)), Some(event));
        assert_eq!(
            pages.pages.values().next().unwrap().frame.unwrap().event(),
            Some(event)
        );
    }
}
