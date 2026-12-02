use std::{collections::VecDeque, time::Duration};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{timeout, Instant};

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;
const FRAME_LIMIT: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(120);

pub const VOICE_SCOPES: [&str; 3] = ["rpc", "rpc.voice.read", "rpc.voice.write"];
pub const NOTIFICATION_SCOPE: &str = "rpc.notifications.read";
pub const INCOMING_VOICE_SCOPES: [&str; 4] = [
    "rpc",
    "rpc.voice.read",
    "rpc.voice.write",
    NOTIFICATION_SCOPE,
];
const VOICE_SETTINGS_UPDATE: &str = "VOICE_SETTINGS_UPDATE";
const VOICE_CHANNEL_SELECT: &str = "VOICE_CHANNEL_SELECT";
const NOTIFICATION_CREATE: &str = "NOTIFICATION_CREATE";
const MESSAGE_UPDATE: &str = "MESSAGE_UPDATE";
const OBSERVATION_LIMIT: usize = 64;

fn is_snowflake(id: &str) -> bool {
    id.len() <= 20
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && id.parse::<u64>().is_ok_and(|id| id != 0)
}

pub struct Rpc<Stream> {
    stream: Stream,
    channel: Option<String>,
    channel_generation: u64,
    received: zeroize::Zeroizing<Vec<u8>>,
    notification_observations: Option<NotificationObservations>,
    incoming: Option<IncomingNotifications>,
}

#[derive(Deserialize)]
struct Message {
    cmd: Option<String>,
    evt: Option<String>,
    nonce: Option<String>,
    #[serde(default)]
    data: Value,
}

struct IncomingNotifications {
    account: String,
    pending: VecDeque<IncomingCall>,
}

pub struct IncomingCall {
    pub channel: String,
    pub message: String,
    pub author: AuthenticatedUser,
    pub received_at: Instant,
}

impl IncomingCall {
    fn parse(data: &Value, account: &str, received_at: Instant) -> Option<Self> {
        let message = &data["message"];
        if message["type"] != 3
            || !message["guild_id"].is_null()
            || !message["call"]["ended_timestamp"].is_null()
            || message["author"]["bot"] == true
        {
            return None;
        }
        let channel = data["channel_id"]
            .as_str()
            .or_else(|| message["channel_id"].as_str())?;
        if message["channel_id"]
            .as_str()
            .is_some_and(|inner| inner != channel)
            || !is_snowflake(channel)
        {
            return None;
        }
        let id = message["id"].as_str().filter(|id| is_snowflake(id))?;
        let author: AuthenticatedUser = serde_json::from_value(message["author"].clone()).ok()?;
        if !is_snowflake(&author.id) || author.id == account {
            return None;
        }
        Some(Self {
            channel: channel.into(),
            message: id.into(),
            author,
            received_at,
        })
    }
}

pub enum SessionUpdate {
    Voice(VoiceSettings),
    Incoming(IncomingCall),
}

struct NotificationObservations {
    account: String,
    start: Instant,
    pending: VecDeque<Observation>,
    latest_call: Option<CallCandidate>,
    probed_channel: Option<String>,
}

struct CallCandidate {
    channel: String,
    message: String,
    author: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Observation {
    pub elapsed: Duration,
    pub event: ObservedEvent,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ObservedEvent {
    VoiceChannelSelect {
        channel_id_present: bool,
    },
    CallMessageUpdate {
        call_present: bool,
        call_end_field_present: bool,
        call_end_time_present: bool,
    },
    NotificationCreate {
        channel_id_present: bool,
        title_present: bool,
        body_present: bool,
        message_present: bool,
        message_kind: MessageKind,
        message_id_present: bool,
        author_id_present: bool,
        author_is_self: Option<bool>,
        author_name_present: bool,
        avatar_present: bool,
        call_present: bool,
        participants_present: bool,
        call_end_field_present: bool,
        call_end_time_present: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct CallChannelSnapshot {
    pub private_channel: bool,
    pub messages_present: bool,
    pub call_message_present: bool,
    pub call_end_time_present: bool,
    pub caller_in_voice: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum MessageKind {
    Call,
    Other,
    Unknown,
}

impl NotificationObservations {
    fn capture(&mut self, message: &Message) -> Result<()> {
        if message.nonce.is_some() || message.cmd.as_deref() != Some("DISPATCH") {
            return Ok(());
        }
        let data = &message.data;
        let event = match message.evt.as_deref() {
            Some(VOICE_CHANNEL_SELECT) => ObservedEvent::VoiceChannelSelect {
                channel_id_present: data["channel_id"].is_string(),
            },
            Some(NOTIFICATION_CREATE) => {
                let entry = &data["message"];
                let author = &entry["author"];
                let author_id = author["id"].as_str();
                let call = &entry["call"];
                let message_kind = match entry["type"].as_u64() {
                    Some(3) => MessageKind::Call,
                    Some(_) => MessageKind::Other,
                    None => MessageKind::Unknown,
                };
                let author_is_self = author_id.map(|id| id == self.account);
                if let Some(call) = IncomingCall::parse(data, &self.account, Instant::now()) {
                    self.latest_call = Some(CallCandidate {
                        channel: call.channel,
                        message: call.message,
                        author: call.author.id,
                    });
                }
                ObservedEvent::NotificationCreate {
                    channel_id_present: data["channel_id"].is_string()
                        || entry["channel_id"].is_string(),
                    title_present: data["title"].is_string(),
                    body_present: data["body"].is_string(),
                    message_present: entry.is_object(),
                    message_kind,
                    message_id_present: entry["id"].is_string(),
                    author_id_present: author_id.is_some(),
                    author_is_self,
                    author_name_present: author["global_name"].is_string()
                        || author["username"].is_string(),
                    avatar_present: author["avatar"].is_string() || data["icon_url"].is_string(),
                    call_present: call.is_object(),
                    participants_present: call["participants"].is_array(),
                    call_end_field_present: call.get("ended_timestamp").is_some(),
                    call_end_time_present: call["ended_timestamp"].is_string(),
                }
            }
            Some(MESSAGE_UPDATE) => {
                let entry = &data["message"];
                if !self.latest_call.as_ref().is_some_and(|call| {
                    data["channel_id"]
                        .as_str()
                        .or_else(|| entry["channel_id"].as_str())
                        == Some(call.channel.as_str())
                        && entry["id"].as_str() == Some(call.message.as_str())
                }) {
                    return Ok(());
                }
                let call = &entry["call"];
                ObservedEvent::CallMessageUpdate {
                    call_present: call.is_object(),
                    call_end_field_present: call.get("ended_timestamp").is_some(),
                    call_end_time_present: call["ended_timestamp"].is_string(),
                }
            }
            _ => return Ok(()),
        };
        anyhow::ensure!(
            self.pending.len() < OBSERVATION_LIMIT,
            "Discord notification observation queue overflowed"
        );
        self.pending.push_back(Observation {
            elapsed: self.start.elapsed(),
            event,
        });
        Ok(())
    }
}

#[derive(Deserialize, PartialEq, Eq)]
pub struct VoiceSettings {
    pub mute: bool,
    pub deaf: bool,
    mode: VoiceMode,
}

#[derive(Deserialize)]
pub struct AuthenticatedUser {
    pub id: String,
    pub username: Option<String>,
    pub global_name: Option<String>,
    pub discriminator: Option<String>,
    pub avatar: Option<String>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct VoiceMode {
    #[serde(rename = "type")]
    kind: String,
}

impl VoiceSettings {
    pub fn is_push_to_talk(&self) -> bool {
        self.mode.kind == "PUSH_TO_TALK"
    }

    pub fn is_voice_activity(&self) -> bool {
        self.mode.kind == "VOICE_ACTIVITY"
    }
}

#[derive(Serialize)]
struct AuthorizationRequest<'a> {
    client_id: &'a str,
    scopes: &'a [&'a str],
    response_type: &'a str,
    code_challenge: &'a str,
    code_challenge_method: &'a str,
}

#[cfg(windows)]
impl Rpc<tokio::net::windows::named_pipe::NamedPipeClient> {
    pub fn desktop_process_id(&self) -> Option<u32> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
        let mut pid = 0;
        let ok = unsafe { GetNamedPipeServerProcessId(self.stream.as_raw_handle(), &mut pid) };
        (ok != 0 && pid != 0).then_some(pid)
    }

    pub fn open() -> Result<Self> {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut last_error = None;
        for index in 0..10 {
            let path = format!(r"\\?\pipe\discord-ipc-{index}");
            match ClientOptions::new().open(path) {
                Ok(stream) => return Ok(Self::new(stream)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => last_error = Some(error),
            }
        }
        match last_error {
            Some(error) => Err(error).context("could not open a Discord IPC pipe"),
            None => bail!("Discord desktop IPC is unavailable"),
        }
    }
}

impl<Stream: AsyncRead + AsyncWrite + Unpin> Rpc<Stream> {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            channel: None,
            channel_generation: 0,
            received: Default::default(),
            notification_observations: None,
            incoming: None,
        }
    }
    pub async fn handshake(&mut self, client_id: &str) -> Result<()> {
        timeout(REQUEST_TIMEOUT, async {
            self.send_json(HANDSHAKE, &json!({"v": 1, "client_id": client_id}))
                .await?;
            let message = self.read_message().await?;
            check_error(&message)?;
            if message.evt.as_deref() != Some("READY") {
                bail!("Discord did not reply with READY");
            }
            Ok(())
        })
        .await
        .context("Discord IPC handshake timed out")?
    }

    pub async fn authorize(
        &mut self,
        client_id: &str,
        challenge: &str,
        scopes: &[&str],
    ) -> Result<String> {
        let args = AuthorizationRequest {
            client_id,
            scopes,
            response_type: "code",
            code_challenge: challenge,
            code_challenge_method: "S256",
        };
        let response = self
            .request("AUTHORIZE", None, Some(args), AUTHORIZATION_TIMEOUT)
            .await?;
        let Value::Object(mut fields) = response else {
            bail!("Discord did not return an authorization code");
        };
        match fields.remove("code") {
            Some(Value::String(code)) if !code.is_empty() => Ok(code),
            _ => bail!("Discord did not return an authorization code"),
        }
    }

    pub async fn authenticate(&mut self, access_token: &str) -> Result<Option<AuthenticatedUser>> {
        #[derive(Serialize)]
        struct Credentials<'a> {
            access_token: &'a str,
        }
        let data = self
            .request(
                "AUTHENTICATE",
                None,
                Some(Credentials { access_token }),
                REQUEST_TIMEOUT,
            )
            .await?;
        let user: Option<AuthenticatedUser> = serde_json::from_value(data["user"].clone()).ok();
        Ok(user.filter(|user| !user.id.is_empty()))
    }

    pub async fn subscribe_channel_selection(&mut self) -> Result<()> {
        self.request(
            "SUBSCRIBE",
            Some(VOICE_CHANNEL_SELECT),
            None::<()>,
            Duration::from_secs(1),
        )
        .await?;
        Ok(())
    }

    pub async fn begin_notification_observation(&mut self, account: String) -> Result<Instant> {
        let start = Instant::now();
        self.notification_observations = Some(NotificationObservations {
            account,
            start,
            pending: VecDeque::new(),
            latest_call: None,
            probed_channel: None,
        });
        let result = self
            .request(
                "SUBSCRIBE",
                Some(NOTIFICATION_CREATE),
                None::<()>,
                REQUEST_TIMEOUT,
            )
            .await;
        if result.is_err() {
            self.notification_observations = None;
        }
        result.context("Discord did not confirm the NOTIFICATION_CREATE subscription")?;
        Ok(start)
    }

    pub async fn next_notification_observation(&mut self) -> Result<Observation> {
        loop {
            let observations = self
                .notification_observations
                .as_mut()
                .context("Discord notification observation is not active")?;
            if let Some(observation) = observations.pending.pop_front() {
                return Ok(observation);
            }
            let message = self.read_message().await?;
            if message.nonce.is_none() {
                check_error(&message)?;
            }
        }
    }

    pub async fn subscribe_call_updates(&mut self) -> Option<Result<()>> {
        let observations = self.notification_observations.as_mut()?;
        let call = observations.latest_call.as_ref()?;
        if observations.probed_channel.is_some() {
            return None;
        }
        // Keep the diagnostic to one controlled DM. Only matched call updates reach the output.
        let channel = call.channel.clone();
        observations.probed_channel = Some(channel.clone());
        let result = self
            .request(
                "SUBSCRIBE",
                Some(MESSAGE_UPDATE),
                Some(json!({"channel_id": channel})),
                Duration::from_secs(2),
            )
            .await
            .map(|_| ());
        Some(result)
    }

    pub async fn sample_call_channel(&mut self) -> Result<Option<CallChannelSnapshot>> {
        let Some(call) = self
            .notification_observations
            .as_ref()
            .and_then(|observations| observations.latest_call.as_ref())
        else {
            return Ok(None);
        };
        let message_id = call.message.clone();
        let author_id = call.author.clone();
        let channel = call.channel.clone();
        let data = self.get_channel(&channel, Duration::from_secs(1)).await?;
        let messages = data["messages"].as_array();
        let call_message = messages
            .and_then(|messages| messages.iter().find(|message| message["id"] == message_id));
        let caller_in_voice = data["voice_states"]
            .as_array()
            .map(|states| states.iter().any(|state| state["user"]["id"] == author_id));
        Ok(Some(CallChannelSnapshot {
            private_channel: data["type"] == 1,
            messages_present: messages.is_some(),
            call_message_present: call_message.is_some(),
            call_end_time_present: call_message
                .is_some_and(|message| message["call"]["ended_timestamp"].is_string()),
            caller_in_voice,
        }))
    }

    async fn get_channel(&mut self, channel: &str, deadline: Duration) -> Result<Value> {
        self.request(
            "GET_CHANNEL",
            None,
            Some(json!({"channel_id": channel})),
            deadline,
        )
        .await
    }

    pub async fn confirm_incoming_call(
        &mut self,
        call: &IncomingCall,
        deadline: Duration,
    ) -> Result<bool> {
        let data = self.get_channel(&call.channel, deadline).await?;
        Ok(data["id"] == call.channel
            && data["type"] == 1
            && data["voice_states"].as_array().is_some_and(|states| {
                states
                    .iter()
                    .any(|state| state["user"]["id"] == call.author.id)
            }))
    }

    pub async fn subscribe_incoming_calls(&mut self, account: &str) -> Result<()> {
        self.incoming = Some(IncomingNotifications {
            account: account.into(),
            pending: VecDeque::new(),
        });
        let result = self
            .request(
                "SUBSCRIBE",
                Some(NOTIFICATION_CREATE),
                None::<()>,
                REQUEST_TIMEOUT,
            )
            .await;
        if result.is_err() {
            self.incoming = None;
        }
        result.context("Discord did not confirm the incoming-call notification subscription")?;
        Ok(())
    }

    pub fn channel_generation(&self) -> u64 {
        self.channel_generation
    }

    pub async fn selected_channel(&mut self, deadline: Duration) -> Result<Value> {
        let data = self
            .request("GET_SELECTED_VOICE_CHANNEL", None, None::<()>, deadline)
            .await?;
        self.observe_channel(data["id"].as_str());
        Ok(data)
    }

    pub async fn leave_selected_channel(&mut self) -> Result<()> {
        self.request(
            "SELECT_VOICE_CHANNEL",
            None,
            Some(json!({"channel_id":null, "navigate":false})),
            Duration::from_secs(3),
        )
        .await?;
        Ok(())
    }

    pub async fn join_private_call(&mut self, channel: &str) -> Result<()> {
        anyhow::ensure!(is_snowflake(channel), "Invalid Discord call channel");
        let selected = self
            .request(
                "SELECT_VOICE_CHANNEL",
                None,
                Some(json!({"channel_id":channel, "navigate":false})),
                Duration::from_secs(3),
            )
            .await?;
        anyhow::ensure!(
            selected["id"] == channel && selected["type"] == 1,
            "Discord did not confirm joining the private call"
        );
        self.observe_channel(Some(channel));
        Ok(())
    }

    fn observe_channel(&mut self, id: Option<&str>) {
        if self.channel.as_deref() != id {
            self.channel = id.map(str::to_owned);
            self.channel_generation += 1;
        }
    }

    pub async fn voice_settings(&mut self) -> Result<VoiceSettings> {
        let data = self
            .request("GET_VOICE_SETTINGS", None, None::<()>, REQUEST_TIMEOUT)
            .await?;
        parse_voice_settings(data)
    }

    pub async fn confirm_voice_write_access(&mut self, settings: &VoiceSettings) -> Result<()> {
        self.request(
            "SET_VOICE_SETTINGS",
            None,
            Some(json!({"mute": settings.mute, "deaf": settings.deaf})),
            REQUEST_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    pub async fn change_voice_setting(&mut self, kind: &str, value: bool) -> Result<()> {
        let settings = match kind {
            "mute" => json!({"mute": value}),
            "deafen" => json!({"deaf": value}),
            _ => bail!("Unsupported voice setting"),
        };
        self.request("SET_VOICE_SETTINGS", None, Some(settings), REQUEST_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn confirm_push_to_talk_release(&mut self) -> Result<()> {
        self.set_push_to_talk(false, REQUEST_TIMEOUT).await
    }

    pub async fn test_push_to_talk_pulse(&mut self) -> Result<()> {
        let channel = self
            .request(
                "GET_SELECTED_VOICE_CHANNEL",
                None,
                None::<()>,
                REQUEST_TIMEOUT,
            )
            .await?;
        if channel["id"].as_str().is_none() {
            bail!("join a private test voice channel before sending a push-to-talk pulse");
        }
        self.confirm_push_to_talk_release().await?;
        let mut countdown = tokio::time::interval(Duration::from_secs(1));
        for seconds in (1..=5).rev() {
            countdown.tick().await;
            println!("Push-to-talk pulse in {seconds}s.");
        }
        countdown.tick().await;
        let hold_duration = Duration::from_secs(1);
        let pressed = self.set_push_to_talk(true, hold_duration).await;
        if pressed.is_ok() {
            tokio::time::sleep(hold_duration).await;
        }
        self.confirm_push_to_talk_release().await?;
        pressed
    }

    pub async fn set_push_to_talk(&mut self, active: bool, deadline: Duration) -> Result<()> {
        self.request(
            "PUSH_TO_TALK",
            None,
            Some(json!({"active": active})),
            deadline,
        )
        .await?;
        Ok(())
    }

    pub async fn subscribe_voice_settings(&mut self) -> Result<()> {
        self.request(
            "SUBSCRIBE",
            Some(VOICE_SETTINGS_UPDATE),
            None::<()>,
            REQUEST_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    pub async fn next_voice_update(&mut self) -> Result<VoiceSettings> {
        loop {
            if let SessionUpdate::Voice(settings) = self.next_session_update().await? {
                return Ok(settings);
            }
        }
    }

    pub async fn next_session_update(&mut self) -> Result<SessionUpdate> {
        loop {
            if let Some(call) = self
                .incoming
                .as_mut()
                .and_then(|incoming| incoming.pending.pop_front())
            {
                return Ok(SessionUpdate::Incoming(call));
            }
            let message = self.read_message().await?;
            if message.nonce.is_none() {
                check_error(&message)?;
                if message.evt.as_deref() == Some(VOICE_SETTINGS_UPDATE) {
                    return Ok(SessionUpdate::Voice(parse_voice_settings(message.data)?));
                }
            }
        }
    }

    async fn request(
        &mut self,
        command: &'static str,
        event: Option<&'static str>,
        args: Option<impl Serialize>,
        deadline: Duration,
    ) -> Result<Value> {
        #[derive(Serialize)]
        struct Request<Args> {
            cmd: &'static str,
            nonce: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            evt: Option<&'static str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            args: Option<Args>,
        }
        let request = Request {
            cmd: command,
            nonce: uuid::Uuid::new_v4().to_string(),
            evt: event,
            args,
        };
        timeout(deadline, async {
            self.send_json(FRAME, &request).await?;
            loop {
                let message = self.read_message().await?;
                if message.nonce.as_deref() != Some(request.nonce.as_str()) {
                    continue;
                }
                check_error(&message)?;
                if message.cmd.as_deref() != Some(command) {
                    bail!("Discord returned an unexpected response to {command}");
                }
                return Ok(message.data);
            }
        })
        .await
        .with_context(|| format!("Discord {command} timed out"))?
        .with_context(|| format!("Discord {command} failed"))
    }

    async fn send_json(&mut self, opcode: u32, value: &impl Serialize) -> Result<()> {
        let bytes = zeroize::Zeroizing::new(serde_json::to_vec(value)?);
        self.send_frame(opcode, &bytes).await
    }

    async fn send_frame(&mut self, opcode: u32, data: &[u8]) -> Result<()> {
        if data.len() > FRAME_LIMIT {
            bail!("Discord IPC frame exceeds the size limit");
        }
        let mut header = [0; 8];
        header[..4].copy_from_slice(&opcode.to_le_bytes());
        header[4..].copy_from_slice(&(data.len() as u32).to_le_bytes());
        self.stream.write_all(&header).await?;
        self.stream.write_all(data).await?;
        self.stream.flush().await?;
        Ok(())
    }

    async fn read_message(&mut self) -> Result<Message> {
        use zeroize::Zeroize;
        loop {
            self.receive_bytes(8).await?;
            let opcode = u32::from_le_bytes(self.received[..4].try_into()?);
            let length = u32::from_le_bytes(self.received[4..8].try_into()?) as usize;
            if length > FRAME_LIMIT {
                bail!("Discord IPC frame exceeds the size limit");
            }
            let end = 8 + length;
            self.receive_bytes(end).await?;
            let data = zeroize::Zeroizing::new(self.received[8..end].to_vec());
            let remainder = self.received.len() - end;
            self.received.copy_within(end.., 0);
            self.received[remainder..].zeroize();
            self.received.truncate(remainder);
            match opcode {
                FRAME => {
                    let message: Message = serde_json::from_slice(&data)
                        .map_err(|_| anyhow!("Discord sent an invalid IPC message"))?;
                    if message.nonce.is_none()
                        && message.evt.as_deref() == Some(VOICE_CHANNEL_SELECT)
                    {
                        self.observe_channel(message.data["channel_id"].as_str());
                    }
                    if let Some(observations) = &mut self.notification_observations {
                        observations.capture(&message)?;
                    }
                    if message.nonce.is_none()
                        && message.cmd.as_deref() == Some("DISPATCH")
                        && message.evt.as_deref() == Some(NOTIFICATION_CREATE)
                    {
                        if let Some(incoming) = &mut self.incoming {
                            if let Some(call) = IncomingCall::parse(
                                &message.data,
                                &incoming.account,
                                Instant::now(),
                            ) {
                                if incoming.pending.len() == OBSERVATION_LIMIT {
                                    incoming.pending.pop_front();
                                }
                                incoming.pending.push_back(call);
                            }
                        }
                    }
                    return Ok(message);
                }
                CLOSE => {
                    let code = serde_json::from_slice::<Value>(&data)
                        .ok()
                        .and_then(|body| body["code"].as_i64());
                    bail!("Discord closed the IPC session (code {code:?})");
                }
                PING => self.send_frame(PONG, &data).await?,
                PONG => {}
                _ => bail!("Discord sent an unsupported IPC opcode"),
            }
        }
    }

    async fn receive_bytes(&mut self, target: usize) -> Result<()> {
        // A select! can cancel a pending read. Keep partial frames between polls.
        let mut buffer = zeroize::Zeroizing::new([0u8; 8192]);
        while self.received.len() < target {
            let count = self.stream.read(&mut buffer[..]).await?;
            if count == 0 {
                bail!("Discord IPC connection closed");
            }
            self.received.extend_from_slice(&buffer[..count]);
        }
        Ok(())
    }
}

fn check_error(message: &Message) -> Result<()> {
    if message.evt.as_deref() == Some("ERROR") {
        if let Some(code) = message.data["code"].as_i64() {
            if code == 5000 {
                let reason = oauth_error_reason(&message.data).unwrap_or("unspecified");
                bail!("Discord rejected OAuth authorization (RPC code {code}, {reason})");
            }
            bail!("Discord rejected the request (RPC code {code})");
        }
        bail!("Discord rejected the request without an RPC error code");
    }
    Ok(())
}

fn oauth_error_reason(data: &Value) -> Option<&'static str> {
    let nested = &data["data"];
    let oauth = &data["error"];
    [
        &data["message"],
        &data["error_description"],
        &nested["message"],
        &nested["error_description"],
        &oauth["message"],
        &oauth["error_description"],
        oauth,
        &nested["error"],
        &oauth["error"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find_map(|value| {
        let value = value.to_ascii_lowercase();
        if value.contains("redirect_uri") || value.contains("redirect uri") {
            Some("redirect URI missing or rejected")
        } else if value.contains("code_challenge") || value.contains("code challenge") {
            Some("PKCE challenge missing or rejected")
        } else if value.contains("invalid_scope")
            || value.contains("invalid scope")
            || value.contains("scope is not allowed")
        {
            Some("OAuth scope rejected")
        } else if value.contains("approved tester")
            || value.contains("not a tester")
            || value.contains("not on the application's list of testers")
        {
            Some("test account is not eligible")
        } else if value.contains("not approved") || value.contains("unauthorized_client") {
            Some("application approval required")
        } else if value.contains("access_denied") || value.contains("user denied") {
            Some("consent denied")
        } else {
            None
        }
    })
}

fn parse_voice_settings(data: Value) -> Result<VoiceSettings> {
    serde_json::from_value(data).map_err(|_| anyhow!("Discord returned incomplete voice settings"))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn read_frame(stream: &mut tokio::io::DuplexStream) -> (u32, Vec<u8>) {
        let opcode = stream.read_u32_le().await.unwrap();
        let length = stream.read_u32_le().await.unwrap();
        let mut data = vec![0; length as usize];
        stream.read_exact(&mut data).await.unwrap();
        (opcode, data)
    }

    #[test]
    fn oauth_errors_report_known_reasons_without_exposing_the_payload() {
        let message: Message = serde_json::from_value(json!({
            "evt": "ERROR",
            "data": {
                "code": 5000,
                "message": "OAuth2 Error",
                "data": {"error_description": "Missing redirect_uri", "code": "private-value"}
            }
        }))
        .unwrap();
        let error = check_error(&message).unwrap_err().to_string();
        assert!(error.contains("redirect URI missing or rejected"));
        assert!(!error.contains("private-value"));
    }

    #[tokio::test]
    async fn handshake_and_request_ignore_unrelated_events_and_answer_ping() {
        let (transport, server) = tokio::io::duplex(1024);
        let mut rpc = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            let (opcode, data) = read_frame(&mut server.stream).await;
            assert_eq!(opcode, HANDSHAKE);
            assert_eq!(
                serde_json::from_slice::<Value>(&data).unwrap(),
                json!({"v": 1, "client_id": "42"})
            );
            server
                .send_json(FRAME, &json!({"cmd": "DISPATCH", "evt": "READY"}))
                .await
                .unwrap();
            let (_, data) = read_frame(&mut server.stream).await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(request["cmd"], "AUTHORIZE");
            assert_eq!(request["args"]["code_challenge_method"], "S256");
            server.send_frame(PING, b"ping").await.unwrap();
            assert_eq!(
                read_frame(&mut server.stream).await,
                (PONG, b"ping".to_vec())
            );
            server
                .send_json(FRAME, &json!({"cmd": "DISPATCH", "evt": "OTHER"}))
                .await
                .unwrap();
            server
                .send_json(
                    FRAME,
                    &json!({
                        "cmd": "AUTHORIZE", "nonce": request["nonce"], "data": {"code": "test-code"}
                    }),
                )
                .await
                .unwrap();
            let (_, data) = read_frame(&mut server.stream).await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(request["cmd"], "GET_VOICE_SETTINGS");
            assert!(request.get("args").is_none());
            server
                .send_json(
                    FRAME,
                    &json!({
                        "cmd": "GET_VOICE_SETTINGS",
                        "nonce": request["nonce"],
                        "data": {"mute": true, "deaf": false, "mode": {"type": "PUSH_TO_TALK"}}
                    }),
                )
                .await
                .unwrap();
            let (_, data) = read_frame(&mut server.stream).await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(request["cmd"], "PUSH_TO_TALK");
            assert_eq!(request["args"], json!({"active": false}));
            server
                .send_json(
                    FRAME,
                    &json!({"cmd": "PUSH_TO_TALK", "nonce": request["nonce"], "data": null}),
                )
                .await
                .unwrap();
        });

        rpc.handshake("42").await.unwrap();
        assert_eq!(
            rpc.authorize("42", "challenge", &VOICE_SCOPES)
                .await
                .unwrap(),
            "test-code"
        );
        let settings = rpc.voice_settings().await.unwrap();
        assert!(settings.mute);
        assert!(!settings.deaf);
        assert!(settings.is_push_to_talk());
        rpc.confirm_push_to_talk_release().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn same_channel_redial_advances_generation_and_leave_targets_current_voice() {
        let (transport, server) = tokio::io::duplex(1024);
        let mut client = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            for index in 0..4 {
                let (_, data) = read_frame(&mut server.stream).await;
                let request: Value = serde_json::from_slice(&data).unwrap();
                let selected = json!({"id": "45", "type": 1});
                let reply = match index {
                    0 => selected,
                    1 => {
                        for channel_id in [Value::Null, json!("45")] {
                            server
                                .send_json(
                                    FRAME,
                                    &json!({
                                        "cmd": "DISPATCH", "evt": "VOICE_CHANNEL_SELECT",
                                        "data": {"channel_id": channel_id}
                                    }),
                                )
                                .await
                                .unwrap();
                        }
                        selected
                    }
                    2 => {
                        assert_eq!(request["cmd"], "SELECT_VOICE_CHANNEL");
                        assert_eq!(
                            request["args"],
                            json!({"channel_id": null, "navigate": false})
                        );
                        Value::Null
                    }
                    _ => Value::Null,
                };
                if index != 2 {
                    assert_eq!(request["cmd"], "GET_SELECTED_VOICE_CHANNEL");
                }
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd": request["cmd"], "nonce": request["nonce"], "data": reply,
                        }),
                    )
                    .await
                    .unwrap();
            }
        });
        let wait = Duration::from_secs(1);
        assert_eq!(client.selected_channel(wait).await.unwrap()["id"], "45");
        let before_redial = client.channel_generation();
        assert_eq!(client.selected_channel(wait).await.unwrap()["id"], "45");
        assert_eq!(client.channel_generation(), before_redial + 2);
        client.leave_selected_channel().await.unwrap();
        assert!(client.selected_channel(wait).await.unwrap().is_null());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn authenticate_retains_optional_display_profile_fields() {
        let (transport, server) = tokio::io::duplex(1024);
        let mut client = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            for user in [
                json!({"id":"42","username":"account","global_name":"Profile Name","avatar":"hash"}),
                json!({"id":"42","username":"account","discriminator":"0","avatar":null}),
            ] {
                let (_, data) = read_frame(&mut server.stream).await;
                let request: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(request["cmd"], "AUTHENTICATE");
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd": "AUTHENTICATE", "nonce": request["nonce"], "data": {"user":user},
                        }),
                    )
                    .await
                    .unwrap();
            }
        });
        let user = client.authenticate("test-token").await.unwrap().unwrap();
        assert_eq!(user.id, "42");
        assert_eq!(user.username.as_deref(), Some("account"));
        assert_eq!(user.global_name.as_deref(), Some("Profile Name"));
        assert_eq!(user.avatar.as_deref(), Some("hash"));
        let user = client.authenticate("test-token").await.unwrap().unwrap();
        assert_eq!(user.discriminator.as_deref(), Some("0"));
        assert!(user.global_name.is_none());
        assert!(user.avatar.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn incoming_dispatches_survive_requests_and_require_a_live_private_caller() {
        let (transport, server) = tokio::io::duplex(4096);
        let mut client = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            let (_, data) = read_frame(&mut server.stream).await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(request["evt"], NOTIFICATION_CREATE);
            let incoming = json!({
                "channel_id":"451","message":{"id":"452","type":3,
                "author":{"id":"221","global_name":"Caller"}}
            });
            let mut normal_dm = incoming.clone();
            normal_dm["message"]["type"] = json!(0);
            let mut outgoing = incoming.clone();
            outgoing["message"]["author"]["id"] = json!("220");
            let mut ended = incoming.clone();
            ended["message"]["call"] = json!({"ended_timestamp":"ended"});
            for data in [normal_dm, outgoing, ended, incoming] {
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd":"DISPATCH","evt":NOTIFICATION_CREATE,"data":data
                        }),
                    )
                    .await
                    .unwrap();
            }
            server
                .send_json(
                    FRAME,
                    &json!({
                        "cmd":"SUBSCRIBE","nonce":request["nonce"]
                    }),
                )
                .await
                .unwrap();
            for (group, caller_present) in [(true, true), (false, true), (false, false)] {
                let (_, data) = read_frame(&mut server.stream).await;
                let request: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(request["cmd"], "GET_CHANNEL");
                assert_eq!(request["args"]["channel_id"], "451");
                let states = if caller_present {
                    json!([{"user":{"id":"221"}}])
                } else {
                    json!([])
                };
                server.send_json(FRAME, &json!({
                    "cmd":"GET_CHANNEL","nonce":request["nonce"],
                    "data":{"id":"451","type":if group { 3 } else { 1 },"voice_states":states},
                })).await.unwrap();
            }
            let (_, data) = read_frame(&mut server.stream).await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(request["cmd"], "SELECT_VOICE_CHANNEL");
            assert_eq!(
                request["args"],
                json!({"channel_id":"451","navigate":false})
            );
            server.send_json(FRAME, &json!({
                "cmd":"SELECT_VOICE_CHANNEL", "nonce":request["nonce"], "data":{"id":"451","type":1}
            })).await.unwrap();
        });
        client.subscribe_incoming_calls("220").await.unwrap();
        let SessionUpdate::Incoming(call) = client.next_session_update().await.unwrap() else {
            panic!("expected the incoming call");
        };
        assert_eq!(call.message, "452");
        assert_eq!(call.author.global_name.as_deref(), Some("Caller"));
        assert!(client.incoming.as_ref().unwrap().pending.is_empty());
        for expected in [false, true, false] {
            assert_eq!(
                client
                    .confirm_incoming_call(&call, Duration::from_secs(1))
                    .await
                    .unwrap(),
                expected
            );
        }
        client.join_private_call(&call.channel).await.unwrap();
        assert_eq!(client.channel_generation(), 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn notification_observation_retains_events_between_replies_and_omits_private_values() {
        let (transport, server) = tokio::io::duplex(4096);
        let mut client = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            for (event, before_reply) in [
                (
                    NOTIFICATION_CREATE,
                    json!({
                        "channel_id": "sensitive-channel",
                        "title": "sensitive-title",
                        "body": "sensitive-body",
                        "icon_url": "https://example.com/sensitive-avatar",
                        "message": {
                            "id": "sensitive-message",
                            "type": 3,
                            "author": {"id":"sensitive-peer","username":"sensitive-name"},
                            "call": {"participants":["sensitive-peer"],"ended_timestamp":null}
                        }
                    }),
                ),
                (
                    VOICE_CHANNEL_SELECT,
                    json!({"channel_id":"sensitive-channel"}),
                ),
            ] {
                let (_, data) = read_frame(&mut server.stream).await;
                let request: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(request["cmd"], "SUBSCRIBE");
                assert_eq!(request["evt"], event);
                assert!(request.get("args").is_none());
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd":"DISPATCH", "evt":event, "data":before_reply
                        }),
                    )
                    .await
                    .unwrap();
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd":"SUBSCRIBE", "evt":event, "nonce":request["nonce"]
                        }),
                    )
                    .await
                    .unwrap();
            }
            for (kind, end) in [(0, Value::Null), (3, json!("sensitive-timestamp"))] {
                server.send_json(FRAME, &json!({
                    "cmd":"DISPATCH", "evt":NOTIFICATION_CREATE, "data":{
                        "message":{"type":kind,"author":{"id":"self-test"},"call":{"ended_timestamp":end}}
                    }
                })).await.unwrap();
            }
        });

        client
            .begin_notification_observation("self-test".into())
            .await
            .unwrap();
        client.subscribe_channel_selection().await.unwrap();
        let call = client.next_notification_observation().await.unwrap();
        assert!(matches!(
            call.event,
            ObservedEvent::NotificationCreate {
                message_kind: MessageKind::Call,
                author_is_self: Some(false),
                call_end_field_present: true,
                call_end_time_present: false,
                channel_id_present: true,
                ..
            }
        ));
        assert!(!format!("{call:?}").contains("sensitive-"));
        let channel = client.next_notification_observation().await.unwrap();
        assert!(matches!(
            channel.event,
            ObservedEvent::VoiceChannelSelect {
                channel_id_present: true
            }
        ));
        assert!(channel.elapsed >= call.elapsed);
        assert!(matches!(
            client.next_notification_observation().await.unwrap().event,
            ObservedEvent::NotificationCreate {
                message_kind: MessageKind::Other,
                author_is_self: Some(true),
                ..
            }
        ));
        assert!(matches!(
            client.next_notification_observation().await.unwrap().event,
            ObservedEvent::NotificationCreate {
                message_kind: MessageKind::Call,
                call_end_time_present: true,
                ..
            }
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn notification_subscription_rejection_is_reported_and_ends_observation() {
        let (transport, server) = tokio::io::duplex(1024);
        let mut client = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            let (_, data) = read_frame(&mut server.stream).await;
            let request: Value = serde_json::from_slice(&data).unwrap();
            server
                .send_json(
                    FRAME,
                    &json!({
                        "cmd":"SUBSCRIBE", "evt":"ERROR", "nonce":request["nonce"],
                        "data":{"code":4006,"message":"private payload"}
                    }),
                )
                .await
                .unwrap();
        });
        let error = client
            .begin_notification_observation("self-test".into())
            .await
            .unwrap_err();
        let report = format!("{error:#}");
        assert!(report.contains("NOTIFICATION_CREATE"));
        assert!(report.contains("4006"));
        assert!(!report.contains("private payload"));
        assert!(client.next_notification_observation().await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn call_lifecycle_probe_only_reports_updates_to_the_notified_call() {
        let (transport, server) = tokio::io::duplex(2048);
        let mut client = Rpc::new(transport);
        let server = tokio::spawn(async move {
            let mut server = Rpc::new(server);
            for (command, event, response) in [
                ("SUBSCRIBE", Some(NOTIFICATION_CREATE), Value::Null),
                ("SUBSCRIBE", Some(MESSAGE_UPDATE), Value::Null),
                (
                    "GET_CHANNEL",
                    None,
                    json!({
                        "type":1,
                        "messages":[{"id":"452","call":{"ended_timestamp":"test-timestamp"}}],
                        "voice_states":[{"user":{"id":"221"}}]
                    }),
                ),
            ] {
                let (_, data) = read_frame(&mut server.stream).await;
                let request: Value = serde_json::from_slice(&data).unwrap();
                assert_eq!(request["cmd"], command);
                assert_eq!(request["evt"].as_str(), event);
                if event != Some(NOTIFICATION_CREATE) {
                    assert_eq!(request["args"]["channel_id"], "451");
                }
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd":command, "nonce":request["nonce"], "data":response,
                        }),
                    )
                    .await
                    .unwrap();
                if event == Some(NOTIFICATION_CREATE) {
                    server.send_json(FRAME, &json!({
                        "cmd":"DISPATCH", "evt":NOTIFICATION_CREATE, "data":{
                            "channel_id":"451", "message":{"id":"452","type":3,"author":{"id":"221"}}
                        }
                    })).await.unwrap();
                }
            }
            for id in ["123", "452"] {
                server
                    .send_json(
                        FRAME,
                        &json!({
                            "cmd":"DISPATCH", "evt":MESSAGE_UPDATE, "data":{
                                "channel_id":"451",
                                "message":{"id":id,"call":{"ended_timestamp":"test-timestamp"}}
                            }
                        }),
                    )
                    .await
                    .unwrap();
            }
        });
        client
            .begin_notification_observation("220".into())
            .await
            .unwrap();
        client.next_notification_observation().await.unwrap();
        client.subscribe_call_updates().await.unwrap().unwrap();
        assert!(client.subscribe_call_updates().await.is_none());
        assert_eq!(
            client.sample_call_channel().await.unwrap(),
            Some(CallChannelSnapshot {
                private_channel: true,
                messages_present: true,
                call_message_present: true,
                call_end_time_present: true,
                caller_in_voice: Some(true),
            })
        );
        assert_eq!(
            client.next_notification_observation().await.unwrap().event,
            ObservedEvent::CallMessageUpdate {
                call_present: true,
                call_end_field_present: true,
                call_end_time_present: true,
            }
        );
        assert!(client.next_notification_observation().await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected_before_reading_payload() {
        let (transport, mut server) = tokio::io::duplex(64);
        let mut rpc = Rpc::new(transport);
        server.write_u32_le(FRAME).await.unwrap();
        server.write_u32_le((FRAME_LIMIT + 1) as u32).await.unwrap();
        let error = rpc.read_message().await.err().unwrap();
        assert!(error.to_string().contains("size limit"));
    }
}
