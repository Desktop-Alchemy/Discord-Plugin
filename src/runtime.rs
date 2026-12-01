use crate::{
    calls::{dm_channel, Calls},
    dynamic::Pages,
    page::{Locale, View, Voice},
};
use alchemy_discord_plugin::{
    oauth::{self, Pkce, Tokens},
    rpc::{Rpc, VoiceSettings, VOICE_SCOPES},
};
use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    time::Duration,
};
use tokio::{net::windows::named_pipe::NamedPipeClient, sync::mpsc, task::JoinHandle};
use zeroize::Zeroizing;

const APP_ID: &str = "1577285088272453716";
const REDIRECT: &str = "http://127.0.0.1/callback";
const STATE_REFRESH: Duration = Duration::from_secs(2);
const CALL_STATE_TTL: Duration = Duration::from_secs(8);
const RECONNECT_DELAY: Duration = Duration::from_secs(8);
const PRESS_TIMEOUT: Duration = Duration::from_millis(850);
const RELEASE_TIMEOUT: Duration = Duration::from_millis(450);
type Discord = Rpc<NamedPipeClient>;
type Connected = (Discord, VoiceSettings, Option<String>, Tokens);
type ConnectionJob = JoinHandle<Result<Option<Connected>>>;

struct Session {
    discord: Discord,
    settings: VoiceSettings,
    account: Option<String>,
    channel_name: Option<String>,
    last_channel_read: Option<tokio::time::Instant>,
    hold: Option<String>,
}

impl Session {
    async fn release(&mut self) -> Result<()> {
        if self.hold.take().is_some() {
            self.discord
                .set_push_to_talk(false, RELEASE_TIMEOUT)
                .await?;
        }
        Ok(())
    }

    async fn hang_up(&mut self, call: &crate::calls::Call) -> Result<()> {
        self.release().await?;
        let current = self
            .discord
            .selected_channel(Duration::from_secs(1))
            .await?;
        if dm_channel(&current) == Some(call.channel.as_str())
            && self.discord.channel_generation() == call.generation
        {
            self.discord.leave_selected_channel().await?;
        }
        Ok(())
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
                        stop(&mut job, &mut session).await;
                        reply(&message, json!({"ok": true}))?;
                        break;
                    }
                    Some("dynamic_pages.changed") => pages.poll()?,
                    None => pages.reply(&message),
                    Some("connection.set") if message["params"]["connect"] == false => {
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
                        let context = pages.call_for_action(&message["params"]);
                        let call = calls.current.as_ref().filter(|call| context == Some(call.session));
                        if let (Some(active), Some(call)) = (session.as_mut(), call) {
                            if active.hang_up(call).await.is_err() {
                                eprintln!("Discord did not confirm the hang-up request");
                            }
                            update_call(active, &mut calls, &mut rebind_call).await;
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
            completed = async { job.as_mut().expect("branch enabled").await }, if job.is_some() => {
                job.take();
                match completed {
                    Ok(Ok(Some((discord, settings, account, current)))) => {
                        status = if current.refresh_token.is_some() { "Authorized" } else { "Upgrade grant" };
                        token = Some(current);
                        session = Some(Session { discord, settings, account, channel_name: None, last_channel_read: None, hold: None });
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
            event = async { session.as_mut().expect("branch enabled").discord.next_voice_update().await }, if session.is_some() => {
                match event {
                    Ok(settings) => {
                        let active = session.as_mut().expect("branch enabled");
                        if (!settings.is_push_to_talk() || settings.mute || settings.deaf) && active.release().await.is_err() {
                            session = None;
                            status = "Unavailable";
                            next_retry = tokio::time::Instant::now() + RECONNECT_DELAY;
                        } else {
                            active.settings = settings;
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
                        update_call(active, &mut calls, &mut rebind_call).await;
                    }
                }
                if job.is_none() && tokio::time::Instant::now() >= next_retry {
                    if let Some(token) = &token {
                        if token.revoke_pending {
                            status = "Revoking";
                            job = Some(tokio::spawn(revoke(token.clone())));
                        } else if session.is_none()
                            || (session.as_ref().is_some_and(|active| active.hold.is_none())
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
        if !pages.has_assignments() || (session.is_none() && status != "Refreshing") {
            calls.clear();
            rebind_call = false;
        }
        let view = View {
            locale: Locale::default(),
            status,
            channel: session
                .as_ref()
                .and_then(|active| active.channel_name.clone()),
            voice: session.as_ref().map(|active| Voice {
                mute: active.settings.mute,
                deaf: active.settings.deaf,
                ptt_mode: active.settings.is_push_to_talk(),
            }),
            peer: calls.current.as_ref().map(Into::into),
        };
        // A visual generation change cancels previous held actions. Keep the
        // displayed frame stable while Discord push-to-talk is being held.
        let allow_render =
            status != "Refreshing" && session.as_ref().is_none_or(|active| active.hold.is_none());
        pages.sync(view, allow_render)?;
        publish(status, session.as_ref())?;
    }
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
            let pkce = Pkce::generate()?;
            let code = Zeroizing::new(
                discord
                    .authorize(APP_ID, &pkce.challenge, &VOICE_SCOPES)
                    .await?,
            );
            let tokens = pkce
                .exchange(APP_ID, &code, Some(REDIRECT), &VOICE_SCOPES)
                .await?;
            anyhow::ensure!(
                tokens.refresh_token.is_some(),
                "Discord did not issue a refresh token"
            );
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
    discord.subscribe_voice_settings().await?;
    let _ = discord.subscribe_channel_selection().await;
    let settings = discord.voice_settings().await?;
    Ok(Some((discord, settings, account, current)))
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
    if active.account.is_none() {
        calls.clear();
        return;
    }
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
            active.channel_name = None;
            calls.clear();
            *rebind = false;
        }
        return;
    };
    active.last_channel_read = Some(tokio::time::Instant::now());
    active.channel_name = channel["name"]
        .as_str()
        .map(|name| {
            name.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(80)
                .collect::<String>()
        })
        .filter(|name| !name.is_empty());
    if std::mem::take(rebind) {
        if let Some(call) = calls
            .current
            .as_mut()
            .filter(|call| dm_channel(&channel) == Some(call.channel.as_str()))
        {
            call.generation = active.discord.channel_generation();
        }
    }
    let generation = active.discord.channel_generation();
    if active.hold.is_some()
        && calls
            .current
            .as_ref()
            .is_some_and(|call| call.generation != generation)
    {
        let _ = active.release().await;
    }
    if let Some(account) = active.account.as_deref() {
        calls.update(&channel, account, generation).await;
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
