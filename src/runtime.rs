use crate::{
    calls::{avatar_url, dm_channel, Avatar, Calls, SelectedVoice},
    desktop::{self, Presence},
    dynamic::Pages,
    incoming::{open_discord, Incoming},
    page::{Account, Alerts, InputMode, Locale, View, Voice},
};
use alchemy_discord_plugin::{
    oauth::{self, Pkce, Tokens},
    rpc::{
        AuthenticatedUser, Rpc, SessionUpdate, VoiceSettings, INCOMING_VOICE_SCOPES, VOICE_SCOPES,
    },
};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    time::Duration,
};
use tokio::{net::windows::named_pipe::NamedPipeClient, sync::mpsc, task::JoinHandle};
use uuid::Uuid;
use zeroize::Zeroizing;

const APP_ID: &str = "1577285088272453716";
const REDIRECT: &str = "http://127.0.0.1/callback";
const STATE_REFRESH: Duration = Duration::from_secs(2);
const CALL_STATE_TTL: Duration = Duration::from_secs(8);
const RECONNECT_DELAY: Duration = Duration::from_secs(8);
const PRESS_TIMEOUT: Duration = Duration::from_millis(850);
const RELEASE_TIMEOUT: Duration = Duration::from_millis(450);
type Discord = Rpc<NamedPipeClient>;
type Connected = (Session, Tokens);
type ConnectionJob = JoinHandle<Result<Option<Connected>>>;

struct Session {
    discord: Discord,
    settings: VoiceSettings,
    account: Option<AuthenticatedUser>,
    avatar: Avatar,
    presence: Option<Presence>,
    presence_read: Option<JoinHandle<Option<Presence>>>,
    selected_voice: SelectedVoice,
    last_channel_read: Option<tokio::time::Instant>,
    hold: Option<String>,
    notification_enabled: bool,
    incoming: Incoming,
    selected_target: Option<VoiceTarget>,
}

struct VoiceTarget {
    event: Uuid,
    channel: String,
    generation: u64,
}

impl Session {
    async fn establish(
        mut discord: Discord,
        account: Option<AuthenticatedUser>,
        notification_requested: bool,
        require_notifications: bool,
    ) -> Result<Self> {
        discord.subscribe_voice_settings().await?;
        let _ = discord.subscribe_channel_selection().await;
        let settings = discord.voice_settings().await?;
        let mut notification_enabled = false;
        if notification_requested {
            let result = match account.as_ref() {
                Some(account) => discord.subscribe_incoming_calls(&account.id).await,
                None => Err(anyhow::anyhow!(
                    "Discord did not return an account identity"
                )),
            };
            match result {
                Ok(()) => notification_enabled = true,
                Err(error) if require_notifications => return Err(error),
                Err(error) => eprintln!("Discord call alerts unavailable: {error:#}"),
            }
        }
        Ok(Self {
            discord,
            settings,
            account,
            avatar: Avatar::default(),
            presence: None,
            presence_read: None,
            selected_voice: SelectedVoice::Unknown,
            last_channel_read: None,
            hold: None,
            notification_enabled,
            incoming: Incoming::default(),
            selected_target: None,
        })
    }

    fn account_id(&self) -> Option<&str> {
        self.account.as_ref().map(|account| account.id.as_str())
    }

    async fn refresh_presence(&mut self) {
        if self
            .presence_read
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            if let Some(read) = self.presence_read.take() {
                self.presence = read.await.unwrap_or_default();
            }
        }
        if self.presence_read.is_none() {
            if let Some((pid, username)) = self.discord.desktop_process_id().zip(
                self.account
                    .as_ref()
                    .and_then(|account| account.username.clone()),
            ) {
                self.presence_read = Some(tokio::task::spawn_blocking(move || {
                    desktop::read_presence(pid, &username)
                }));
            }
        }
    }

    async fn release(&mut self) -> Result<()> {
        if self.hold.take().is_some() {
            self.discord
                .set_push_to_talk(false, RELEASE_TIMEOUT)
                .await?;
        }
        Ok(())
    }

    async fn leave_voice(&mut self, event: Uuid) -> Result<()> {
        let Some(target) = self
            .selected_target
            .as_ref()
            .filter(|target| target.event == event)
        else {
            return Ok(());
        };
        let channel = target.channel.clone();
        let generation = target.generation;
        let current = self
            .discord
            .selected_channel(Duration::from_secs(1))
            .await?;
        if current["id"] != channel || self.discord.channel_generation() != generation {
            return Ok(());
        }
        self.release().await?;
        if self.discord.channel_generation() == generation {
            self.discord.leave_selected_channel().await?;
        }
        Ok(())
    }

    async fn profile(&mut self) -> Option<Account> {
        let account = self.account.as_ref()?;
        self.avatar.set_url(avatar_url(
            &account.id,
            account.avatar.as_deref(),
            account.discriminator.as_deref(),
        ));
        self.avatar.collect().await;
        Some(Account {
            avatar: self.avatar.image.clone(),
            presence: self.presence,
        })
    }

    async fn action(&mut self, params: &Value) -> Result<()> {
        let Some(id) = params["invocation_id"].as_str() else {
            return Ok(());
        };
        let kind = params["action_id"].as_str().unwrap_or_default();
        let phase = params["phase"].as_str();
        if phase != Some("press") {
            if self.hold.as_deref() == Some(id) {
                self.release().await?;
            }
            return Ok(());
        }
        match kind {
            "mute" | "deafen" => {
                self.release().await?;
                let current = self.discord.voice_settings().await?;
                let target = if kind == "mute" {
                    !current.mute
                } else {
                    !current.deaf
                };
                self.discord.change_voice_setting(kind, target).await?;
                self.settings = self.discord.voice_settings().await?;
            }
            "ptt"
                if self.settings.is_push_to_talk()
                    && self.hold.is_none()
                    && !self.settings.mute
                    && !self.settings.deaf =>
            {
                // Record the press before sending so a missing acknowledgment still gets a release.
                self.hold = Some(id.to_owned());
                if let Err(error) = self.discord.set_push_to_talk(true, PRESS_TIMEOUT).await {
                    let _ = self.release().await;
                    return Err(error);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

pub async fn run() -> Result<()> {
    let mut input = host_input();
    let Some(hello) = input.recv().await else {
        return Ok(());
    };
    anyhow::ensure!(
        hello["method"] == "initialize"
            && hello["params"]["apiVersion"] == 3
            && hello["params"]["capabilities"]["bound_actions"] == true,
        "The host does not support Discord action bindings"
    );
    reply(&hello, json!({"apiVersion": 3}))?;
    let capabilities = &hello["params"]["capabilities"];
    let mut pages = Pages::new(
        capabilities["dynamic_pages_v1"] == true,
        capabilities["dynamic_pages_canvas_2x"] == true,
    );
    let mut calls = Calls::default();
    let mut rebind_call = false;

    let mut token = match crate::credentials::read() {
        Ok(token) => token,
        Err(error) => {
            eprintln!("Could not read saved Discord authorization: {error}");
            None
        }
    };
    let mut session: Option<Session> = None;
    let mut job: Option<ConnectionJob> = None;
    let mut upgrade: Option<JoinHandle<Result<Connected>>> = None;
    let mut upgrade_failed = false;
    let mut explicit = false;
    let mut status = if token.as_ref().is_some_and(|token| token.revoke_pending) {
        "Revoking"
    } else if token.is_some() {
        "Offline"
    } else {
        "Unauthorized"
    };
    let mut next_retry = tokio::time::Instant::now();
    let mut ticker = tokio::time::interval(STATE_REFRESH);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    publish(status, None)?;

    loop {
        tokio::select! {
            biased;
            message = input.recv() => {
                let Some(message) = message else { break; };
                match message["method"].as_str() {
                    Some("ping") => reply(&message, json!({"ok": true}))?,
                    Some("shutdown") => {
                        cancel_upgrade(&mut upgrade).await;
                        stop(&mut job, &mut session).await;
                        reply(&message, json!({"ok": true}))?;
                        break;
                    }
                    Some("dynamic_pages.changed") => pages.poll()?,
                    None => pages.reply(&message),
                    Some("connection.set") if message["params"]["connect"] == false => {
                        cancel_upgrade(&mut upgrade).await;
                        stop(&mut job, &mut session).await;
                        if let Ok(Some(latest)) = crate::credentials::read() {
                            token = Some(latest);
                        }
                        if let Some(saved) = token.as_mut() {
                            saved.revoke_pending = true;
                            if let Err(error) = crate::credentials::write(saved) {
                                eprintln!("Could not persist pending Discord revocation: {error}");
                                status = "Storage error";
                                // Still attempt revocation now, without resuming this grant in this run.
                            } else {
                                status = "Revoking";
                            }
                            job = Some(tokio::spawn(revoke(saved.clone())));
                        } else {
                            status = "Unauthorized";
                        }
                    }
                    Some("connection.set") if message["params"]["connect"] == true
                        && job.is_none()
                        && !token.as_ref().is_some_and(|saved| saved.revoke_pending)
                        && (session.is_none() || token.as_ref().is_some_and(|saved| saved.refresh_token.is_none())) => {
                        stop(&mut job, &mut session).await;
                        explicit = true;
                        status = "Authorizing";
                        job = Some(tokio::spawn(connect(None)));
                    }
                    Some("action.invoke") if message["params"]["action_id"] == "hang_up" => {
                        if let (Some(active), Some(target)) = (session.as_mut(), pages.voice_for_action(&message["params"])) {
                            if active.leave_voice(target).await.is_err() {
                                eprintln!("Discord did not confirm leaving voice");
                            }
                            update_call(active, &mut calls, &mut rebind_call).await;
                        }
                    }
                    Some("action.invoke") if message["params"]["action_id"] == "enable_alerts" => {
                        if pages.can_enable_alerts(&message["params"])
                            && job.is_none()
                            && upgrade.is_none()
                            && session.as_ref().is_some_and(|active| !active.notification_enabled && active.account.is_some())
                        {
                            upgrade_failed = false;
                            upgrade = Some(tokio::spawn(upgrade_notifications()));
                        }
                    }
                    Some("action.invoke") if message["params"]["action_id"] == "open_discord" => {
                        if let (Some(event), Some(active)) =
                            (pages.ring_for_action(&message["params"]), session.as_mut())
                        {
                            active.incoming.open(&mut active.discord, event).await;
                        }
                    }
                    Some("action.invoke") if message["params"]["action_id"] == "answer_call" => {
                        if let (Some(event), Some(active)) = (pages.ring_for_action(&message["params"]), session.as_mut()) {
                            if active.hold.is_none() {
                                active.incoming.answer(&mut active.discord, event).await;
                                update_call(active, &mut calls, &mut rebind_call).await;
                            }
                        }
                    }
                    Some("action.invoke") if message["params"]["action_id"] == "decline_call" => {
                        if let (Some(event), Some(active)) = (pages.ring_for_action(&message["params"]), session.as_mut()) {
                            if let Some(username) = active.account.as_ref().and_then(|account| account.username.as_deref()) {
                                active.incoming.decline(&mut active.discord, event, username).await;
                            }
                        }
                    }
                    Some("action.invoke") if message["params"]["action_id"] == "open_app" => {
                        if pages.can_open_app(&message["params"]) {
                            let _ = open_discord(None);
                        }
                    }
                    Some("action.cancel_all") | Some("action.invoke") if session.is_some() => {
                        let active = session.as_mut().expect("checked above");
                        let result = if message["method"] == "action.cancel_all" {
                            active.release().await
                        } else {
                            active.action(&message["params"]).await
                        };
                        if let Err(error) = result {
                            eprintln!("Discord action failed: {error:#}");
                            stop(&mut job, &mut session).await;
                            status = "Unavailable";
                            next_retry = tokio::time::Instant::now() + RECONNECT_DELAY;
                        }
                    }
                    _ => continue,
                }
            }
            completed = async { upgrade.as_mut().expect("branch enabled").await },
                if upgrade.is_some() && session.as_ref().is_some_and(|active| active.hold.is_none()) => {
                upgrade.take();
                let result = completed.context("Discord call alert authorization ended").and_then(|result| result);
                let old_account = session.as_ref().and_then(Session::account_id);
                match result.and_then(|(active, current)| {
                    anyhow::ensure!(old_account.is_some() && active.account_id() == old_account,
                        "Discord call alert authorization used a different account");
                    crate::credentials::write(&current)?;
                    Ok((active, current))
                }) {
                    Ok((mut active, current)) => {
                        token = Some(current);
                        status = "Authorized";
                        upgrade_failed = false;
                        rebind_call = calls.current.is_some();
                        if pages.has_assignments() {
                            update_call(&mut active, &mut calls, &mut rebind_call).await;
                        }
                        session = Some(active);
                    }
                    Err(error) => {
                        eprintln!("Discord call alert authorization failed: {error:#}");
                        upgrade_failed = true;
                    }
                }
            }
            completed = async { job.as_mut().expect("branch enabled").await }, if job.is_some() => {
                job.take();
                match completed {
                    Ok(Ok(Some((mut active, current)))) => {
                        status = if current.refresh_token.is_some() { "Authorized" } else { "Upgrade grant" };
                        token = Some(current);
                        if rebind_call && pages.has_assignments() {
                            update_call(&mut active, &mut calls, &mut rebind_call).await;
                        }
                        session = Some(active);
                    }
                    Ok(Ok(None)) => {
                        token = None;
                        status = "Unauthorized";
                    }
                    Ok(Err(error)) => {
                        eprintln!("Discord connection failed: {error:#}");
                        if token.as_ref().is_some_and(|saved| saved.revoke_pending) {
                            status = "Revoke failed";
                        } else if expired(&error) || oauth::invalid_grant(&error) {
                            token = None;
                            if let Err(error) = crate::credentials::clear() {
                                eprintln!("Could not remove expired Discord authorization: {error}");
                            }
                            status = "Reauthorize";
                        } else {
                            // A refresh may have rotated the token before IPC failed.
                            if let Ok(Some(saved)) = crate::credentials::read() {
                                token = Some(saved);
                            }
                            status = if explicit { "Authorization failed" } else { "Offline" };
                        }
                        next_retry = tokio::time::Instant::now() + RECONNECT_DELAY;
                    }
                    Err(error) => {
                        eprintln!("Discord connection task ended: {error}");
                        status = "Authorization failed";
                        next_retry = tokio::time::Instant::now() + RECONNECT_DELAY;
                    }
                }
            }
            event = async { session.as_mut().expect("branch enabled").discord.next_session_update().await }, if session.is_some() => {
                match event {
                    Ok(SessionUpdate::Voice(settings)) => {
                        let active = session.as_mut().expect("branch enabled");
                        if (!settings.is_push_to_talk() || settings.mute || settings.deaf) && active.release().await.is_err() {
                            session = None;
                            status = "Unavailable";
                            next_retry = tokio::time::Instant::now() + RECONNECT_DELAY;
                        } else {
                            active.settings = settings;
                        }
                    }
                    Ok(SessionUpdate::Incoming(notification)) => {
                        if pages.has_assignments() {
                            let active = session.as_mut().expect("branch enabled");
                            if active.hold.is_none() {
                                update_call(active, &mut calls, &mut rebind_call).await;
                                if matches!(active.selected_voice, SelectedVoice::Idle) {
                                    active.incoming.observe(&mut active.discord, notification).await;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("Discord session ended: {error:#}");
                        session = None;
                        status = "Offline";
                        next_retry = tokio::time::Instant::now() + RECONNECT_DELAY;
                    }
                }
            }
            _ = ticker.tick() => {
                pages.poll()?;
                if pages.has_assignments() {
                    if let Some(active) = session.as_mut() {
                        active.refresh_presence().await;
                        update_call(active, &mut calls, &mut rebind_call).await;
                        if active.hold.is_none() && active.incoming.has_alert() {
                            active.incoming.recheck(&mut active.discord).await;
                        }
                    }
                }
                if job.is_none() && upgrade.is_none() && tokio::time::Instant::now() >= next_retry {
                    if let Some(token) = &token {
                        if token.revoke_pending {
                            status = "Revoking";
                            job = Some(tokio::spawn(revoke(token.clone())));
                        } else if session.is_none()
                            || (session.as_ref().is_some_and(|active| active.hold.is_none() && !active.incoming.has_alert())
                                && oauth::unix_now().is_ok_and(|now| token.refresh_due(now)))
                        {
                            if session.take().is_some() {
                                rebind_call = calls.current.is_some();
                                status = "Refreshing";
                            }
                            explicit = false;
                            job = Some(tokio::spawn(connect(Some(token.clone()))));
                        }
                    }
                }
            }
        }
        if session.is_none() || !pages.has_assignments() {
            cancel_upgrade(&mut upgrade).await;
        }
        if !pages.has_assignments() || (session.is_none() && status != "Refreshing") {
            calls.clear();
            rebind_call = false;
        }
        let account = match session.as_mut() {
            Some(active) if pages.has_assignments() => active.profile().await,
            Some(active) => {
                active.avatar.set_url(None);
                active.presence = None;
                if let Some(read) = active.presence_read.take() {
                    read.abort();
                }
                active.selected_voice = SelectedVoice::Unknown;
                active.last_channel_read = None;
                active.selected_target = None;
                active.incoming.clear();
                None
            }
            None => None,
        };
        let ring = match session.as_mut() {
            Some(active) => active.incoming.view().await,
            None => None,
        };
        let alerts = match session.as_ref() {
            Some(active) if !active.notification_enabled && active.account.is_some() => {
                if upgrade.is_some() {
                    Alerts::Authorizing
                } else if upgrade_failed {
                    Alerts::Failed
                } else {
                    Alerts::Available
                }
            }
            _ => Alerts::Enabled,
        };
        let view = View {
            locale: Locale::default(),
            status,
            account,
            selected_voice: session
                .as_ref()
                .map_or_else(SelectedVoice::default, |active| {
                    active.selected_voice.clone()
                }),
            voice: session.as_ref().map(|active| Voice {
                mute: active.settings.mute,
                deaf: active.settings.deaf,
                mode: if active.settings.is_push_to_talk() {
                    InputMode::PushToTalk
                } else if active.settings.is_voice_activity() {
                    InputMode::Activity
                } else {
                    InputMode::Unknown
                },
            }),
            peer: calls.current.as_ref().map(Into::into),
            ring,
            alerts,
            voice_target: session
                .as_ref()
                .and_then(|active| active.selected_target.as_ref().map(|target| target.event)),
        };
        // A visual generation change cancels previous held actions. Keep the
        // displayed frame stable while Discord push-to-talk is being held.
        let allow_render =
            status != "Refreshing" && session.as_ref().is_none_or(|active| active.hold.is_none());
        pages.sync(view, allow_render)?;
        publish(status, session.as_ref())?;
    }
    cancel_upgrade(&mut upgrade).await;
    stop(&mut job, &mut session).await;
    Ok(())
}

async fn open_ready() -> Result<Discord> {
    let mut discord = Discord::open()?;
    discord.handshake(APP_ID).await?;
    Ok(discord)
}

async fn connect(saved: Option<Tokens>) -> Result<Option<Connected>> {
    let mut discord = open_ready().await?;
    let mut refreshed = false;
    let mut current = match saved {
        Some(saved) if saved.refresh_due(oauth::unix_now()?) => {
            refreshed = true;
            refresh_and_save(&saved).await?
        }
        Some(saved) => saved,
        None => {
            let tokens = authorize(&mut discord, &VOICE_SCOPES).await?;
            crate::credentials::write(&tokens)?;
            tokens
        }
    };
    let account = match discord.authenticate(&current.access_token).await {
        Ok(account) => account,
        Err(error) => {
            if refreshed || !expired(&error) || current.refresh_token.is_none() {
                return Err(error);
            }
            current = refresh_and_save(&current).await?;
            drop(discord);
            discord = open_ready().await?;
            discord.authenticate(&current.access_token).await?
        }
    };
    let session = Session::establish(discord, account, current.notification_read, false).await?;
    Ok(Some((session, current)))
}

async fn authorize(discord: &mut Discord, scopes: &[&str]) -> Result<Tokens> {
    let pkce = Pkce::generate()?;
    let code = Zeroizing::new(discord.authorize(APP_ID, &pkce.challenge, scopes).await?);
    let tokens = pkce.exchange(APP_ID, &code, Some(REDIRECT), scopes).await?;
    anyhow::ensure!(
        tokens.refresh_token.is_some(),
        "Discord did not issue a refresh token"
    );
    Ok(tokens)
}

async fn upgrade_notifications() -> Result<Connected> {
    let mut discord = open_ready().await?;
    let tokens = authorize(&mut discord, &INCOMING_VOICE_SCOPES).await?;
    let account = discord.authenticate(&tokens.access_token).await?;
    let session = Session::establish(discord, account, true, true).await?;
    Ok((session, tokens))
}

async fn cancel_upgrade(upgrade: &mut Option<JoinHandle<Result<Connected>>>) {
    if let Some(job) = upgrade.take() {
        job.abort();
        let _ = job.await;
    }
}

async fn refresh_and_save(tokens: &Tokens) -> Result<Tokens> {
    let refreshed = tokens.refresh(APP_ID, &VOICE_SCOPES).await?;
    // Save the rotated refresh credential before the Discord IPC can fail.
    crate::credentials::write(&refreshed)
        .context("Could not save refreshed Discord authorization")?;
    Ok(refreshed)
}

async fn revoke(tokens: Tokens) -> Result<Option<Connected>> {
    tokens.revoke(APP_ID).await?;
    crate::credentials::clear()?;
    Ok(None)
}

fn expired(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let text = cause.to_string();
        text.ends_with("(RPC code 4009)") || text.ends_with("(code Some(4003))")
    })
}

async fn stop(job: &mut Option<ConnectionJob>, session: &mut Option<Session>) {
    if let Some(job) = job.take() {
        job.abort();
        let _ = job.await;
    }
    if let Some(mut session) = session.take() {
        if let Err(error) = session.release().await {
            eprintln!("Discord did not acknowledge push-to-talk release: {error:#}");
        }
    }
}

async fn update_call(active: &mut Session, calls: &mut Calls, rebind: &mut bool) {
    let deadline = if active.hold.is_some() {
        Duration::from_millis(350)
    } else {
        Duration::from_secs(1)
    };
    let Ok(channel) = active.discord.selected_channel(deadline).await else {
        if active
            .last_channel_read
            .is_none_or(|last| last.elapsed() >= CALL_STATE_TTL)
        {
            active.selected_voice = SelectedVoice::Unknown;
            active.selected_target = None;
            active.incoming.clear();
            calls.clear();
            *rebind = false;
        }
        return;
    };
    active.last_channel_read = Some(tokio::time::Instant::now());
    let account = active.account.as_ref().map(|account| account.id.as_str());
    active.selected_voice = SelectedVoice::from_channel(&channel, account);
    if std::mem::take(rebind) {
        if let Some(call) = calls.current.as_mut().filter(|call| {
            dm_channel(&channel) == Some(call.channel.as_str())
                && account == Some(call.account.as_str())
        }) {
            call.generation = active.discord.channel_generation();
        }
    }
    let generation = active.discord.channel_generation();
    active.selected_target = channel["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(|channel| {
            active
                .selected_target
                .take()
                .filter(|target| target.channel == channel && target.generation == generation)
                .unwrap_or_else(|| VoiceTarget {
                    event: Uuid::new_v4(),
                    channel: channel.into(),
                    generation,
                })
        });
    if active.hold.is_some()
        && calls
            .current
            .as_ref()
            .is_some_and(|call| call.generation != generation)
    {
        let _ = active.release().await;
    }
    match active.account.as_ref() {
        Some(account) => calls.update(&channel, &account.id, generation).await,
        None => calls.clear(),
    }
    if let Some(call) = calls.current.as_mut() {
        active.incoming.hand_off(call);
    } else if let Some(channel) = channel["id"].as_str() {
        active.incoming.keep_for_selected_channel(channel);
    }
}

fn host_input() -> mpsc::Receiver<Value> {
    let (sender, receiver) = mpsc::channel(32);
    // No Tokio blocking I/O task survives shutdown while it waits for the host pipe.
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut input = stdin.lock();
        loop {
            let mut line = Vec::new();
            let read =
                std::io::Read::take(&mut input, 1024 * 1024 + 1).read_until(b'\n', &mut line);
            if !matches!(read, Ok(1..=1048576)) || line.last() != Some(&b'\n') {
                break;
            }
            let Ok(message) = serde_json::from_slice(&line) else {
                break;
            };
            if sender.blocking_send(message).is_err() {
                break;
            }
        }
    });
    receiver
}

pub(crate) fn send(message: &Value) -> Result<()> {
    let mut output = io::stdout().lock();
    writeln!(output, "{message}")?;
    output.flush()?;
    Ok(())
}

fn reply(request: &Value, result: Value) -> Result<()> {
    send(&json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
}

fn publish(status: &str, session: Option<&Session>) -> Result<()> {
    let (mute, deaf, ptt) = match session {
        None => ("—", "—", "—"),
        Some(session) => (
            if session.settings.mute || session.settings.deaf {
                "Muted"
            } else {
                "Live"
            },
            if session.settings.deaf { "Off" } else { "On" },
            if session.hold.is_some() {
                "Held"
            } else if !session.settings.is_push_to_talk() {
                "Set mode"
            } else if session.settings.mute || session.settings.deaf {
                "Muted"
            } else {
                "Ready"
            },
        ),
    };
    let samples = [
        ("connection", "DISCORD", status),
        ("mute", "MIC", mute),
        ("ptt", "PUSH TO TALK", ptt),
        ("deafen", "OUTPUT", deaf),
    ]
    .map(|(widget_id, title, value)| {
        json!({"widget_id":widget_id,"title":title,"value":value,"valid":true})
    });
    send(&json!({"jsonrpc":"2.0","method":"widgets.publish_batch","params":samples}))
}
