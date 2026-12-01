use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;
const FRAME_LIMIT: usize = 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const AUTHORIZATION_TIMEOUT: Duration = Duration::from_secs(120);

pub const VOICE_SCOPES: [&str; 3] = ["rpc", "rpc.voice.read", "rpc.voice.write"];
const VOICE_SETTINGS_UPDATE: &str = "VOICE_SETTINGS_UPDATE";

pub struct Rpc<Stream> {
    stream: Stream,
    channel: Option<String>,
    channel_generation: u64,
    received: zeroize::Zeroizing<Vec<u8>>,
}

#[derive(Deserialize)]
struct Message {
    cmd: Option<String>,
    evt: Option<String>,
    nonce: Option<String>,
    #[serde(default)]
    data: Value,
}

#[derive(Deserialize, PartialEq, Eq)]
pub struct VoiceSettings {
    pub mute: bool,
    pub deaf: bool,
    mode: VoiceMode,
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

    pub async fn authenticate(&mut self, access_token: &str) -> Result<Option<String>> {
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
        Ok(data["user"]["id"].as_str().map(str::to_owned))
    }

    pub async fn subscribe_channel_selection(&mut self) -> Result<()> {
        self.request(
            "SUBSCRIBE",
            Some("VOICE_CHANNEL_SELECT"),
            None::<()>,
            Duration::from_secs(1),
        )
        .await?;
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
            let message = self.read_message().await?;
            if message.nonce.is_none() {
                check_error(&message)?;
                if message.evt.as_deref() == Some(VOICE_SETTINGS_UPDATE) {
                    return parse_voice_settings(message.data);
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
                        && message.evt.as_deref() == Some("VOICE_CHANNEL_SELECT")
                    {
                        self.observe_channel(message.data["channel_id"].as_str());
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
    async fn oversized_frame_is_rejected_before_reading_payload() {
        let (transport, mut server) = tokio::io::duplex(64);
        let mut rpc = Rpc::new(transport);
        server.write_u32_le(FRAME).await.unwrap();
        server.write_u32_le((FRAME_LIMIT + 1) as u32).await.unwrap();
        let error = rpc.read_message().await.err().unwrap();
        assert!(error.to_string().contains("size limit"));
    }
}
