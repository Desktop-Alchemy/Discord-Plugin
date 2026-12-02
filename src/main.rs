#[cfg(windows)]
use alchemy_discord_plugin::{oauth, rpc};

#[cfg(windows)]
use std::time::Duration;

#[cfg(windows)]
use anyhow::{bail, Context, Result};

#[cfg(windows)]
const HELP: &str = "\
Usage: alchemy-discord-check handshake <app-id>
       alchemy-discord-check authorize <app-id> [--redirect-uri <registered-uri>]
                               [--scope-check rpc|voice-read]
                               [--check-refresh] [--check-voice-write]
                               [--check-ptt-release | --check-ptt-pulse] [--watch] [--check-dm]
       alchemy-discord-check authorize <app-id> --redirect-uri <registered-uri> --check-incoming

handshake   Connect to the running Discord desktop client and check for READY.
authorize   Request user consent and verify read access to Discord voice settings.
--scope-check       Limit the authorization test to base RPC or RPC with voice read access.
--check-refresh     Renew the authorization before authenticating the IPC session.
--check-voice-write  Resubmit the current mute and deafen values. Use a test account.
--check-ptt-release  Send only the release command in Discord push-to-talk mode.
--check-ptt-pulse    Briefly transmit in the current voice channel. Use a private test channel.
--watch     Observe voice-settings updates for up to 30 seconds after authorization.
--check-dm  Observe private-call eligibility for up to 60 seconds without logging identities.
--check-incoming  Request notification read access and observe call-related event shapes for
                  up to 180 seconds. Use a test account and a second account to place calls.

Use an application you own. Tokens and authorization codes are kept in memory.";

#[cfg(not(windows))]
fn main() {
    eprintln!("This check requires Discord Desktop on Windows.");
    std::process::exit(1);
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let Some(command) = arguments.next() else {
        println!("{HELP}");
        return Ok(());
    };
    if matches!(command.as_str(), "-h" | "--help") {
        println!("{HELP}");
        return Ok(());
    }
    if !matches!(command.as_str(), "handshake" | "authorize") {
        bail!("choose handshake or authorize");
    }
    let client_id = arguments
        .next()
        .context("supply your Discord application ID")?;
    if !client_id.bytes().all(|byte| byte.is_ascii_digit())
        || !client_id.parse::<u64>().is_ok_and(|id| id != 0)
    {
        bail!("the application ID must be a nonzero Discord snowflake");
    }
    let mut redirect_uri = None;
    let mut scope_check: Option<&[&str]> = None;
    let mut watch = false;
    let mut check_voice_write = false;
    let mut check_ptt_release = false;
    let mut check_ptt_pulse = false;
    let mut check_refresh = false;
    let mut check_dm = false;
    let mut check_incoming = false;
    while let Some(argument) = arguments.next() {
        match (command.as_str(), argument.as_str()) {
            ("authorize", "--redirect-uri") if redirect_uri.is_none() => {
                redirect_uri = Some(
                    arguments
                        .next()
                        .context("supply the exact registered redirect URI")?,
                );
            }
            ("authorize", "--scope-check") if scope_check.is_none() => {
                scope_check = Some(match arguments.next().as_deref() {
                    Some("rpc") => &["rpc"],
                    Some("voice-read") => &["rpc", "rpc.voice.read"],
                    _ => bail!("choose rpc or voice-read for --scope-check"),
                });
            }
            ("authorize", "--watch") if !watch => watch = true,
            ("authorize", "--check-voice-write") if !check_voice_write => check_voice_write = true,
            ("authorize", "--check-ptt-release") if !check_ptt_release => check_ptt_release = true,
            ("authorize", "--check-ptt-pulse") if !check_ptt_pulse => check_ptt_pulse = true,
            ("authorize", "--check-refresh") if !check_refresh => check_refresh = true,
            ("authorize", "--check-dm") if !check_dm => check_dm = true,
            ("authorize", "--check-incoming") if !check_incoming => check_incoming = true,
            _ => bail!("unsupported option for this command; see --help"),
        }
    }
    if let Some(uri) = redirect_uri.as_deref() {
        url::Url::parse(uri).map_err(|_| anyhow::anyhow!("the redirect URI is invalid"))?;
    }
    if check_incoming
        && (scope_check.is_some()
            || watch
            || check_voice_write
            || check_ptt_release
            || check_ptt_pulse
            || check_dm)
    {
        bail!("run --check-incoming separately from the other scope and voice checks");
    }
    let incoming_scopes = ["rpc", "rpc.voice.read", rpc::NOTIFICATION_SCOPE];
    let scopes = if check_incoming {
        &incoming_scopes
    } else {
        scope_check.unwrap_or(&rpc::VOICE_SCOPES)
    };
    let can_read_voice = scopes.contains(&"rpc.voice.read");
    if (watch && !can_read_voice)
        || ((check_voice_write || check_ptt_release || check_ptt_pulse)
            && !scopes.contains(&"rpc.voice.write"))
    {
        bail!("the requested checks require additional voice scopes");
    }
    if check_ptt_release && check_ptt_pulse {
        bail!("choose either --check-ptt-release or --check-ptt-pulse");
    }

    let mut discord = rpc::Rpc::open()?;
    discord.handshake(&client_id).await?;
    println!("Discord Desktop acknowledged the IPC handshake.");
    if command == "handshake" {
        return Ok(());
    }

    let pkce = oauth::Pkce::generate()?;
    println!("Waiting for approval in Discord Desktop.");
    let code = zeroize::Zeroizing::new(
        discord
            .authorize(&client_id, &pkce.challenge, scopes)
            .await?,
    );
    println!("Discord returned an authorization code.");
    let mut token = pkce
        .exchange(&client_id, &code, redirect_uri.as_deref(), scopes)
        .await?;
    drop(code);
    drop(pkce);
    if check_refresh {
        token = token.refresh(&client_id, scopes).await?;
        println!("Discord refreshed the authorization without another approval prompt.");
    }
    let account = discord.authenticate(&token.access_token).await?;
    drop(token);
    println!("Discord authenticated the IPC session and granted the required scopes.");
    if check_incoming {
        let account = account.context("Discord authentication returned no account identity")?;
        return check_incoming_notifications(&mut discord, account.id).await;
    }
    if !can_read_voice {
        return Ok(());
    }

    let settings = discord.voice_settings().await?;
    print_settings(&settings);
    if check_voice_write {
        discord.confirm_voice_write_access(&settings).await?;
        println!("Discord acknowledged resubmitting the current mute and deafen values.");
    }
    if (check_ptt_release || check_ptt_pulse) && !settings.is_push_to_talk() {
        bail!("the push-to-talk check requires Discord's push-to-talk input mode");
    }
    if check_ptt_release {
        discord.confirm_push_to_talk_release().await?;
        println!("Discord acknowledged the push-to-talk release request.");
    }
    if check_ptt_pulse {
        discord.test_push_to_talk_pulse().await?;
        println!("Discord acknowledged the push-to-talk press and release requests.");
    }
    if check_dm {
        let account = account.context("Discord authentication returned no account identity")?;
        let subscription = discord.subscribe_channel_selection().await.is_ok();
        println!("Discord channel-selection subscription accepted: {subscription}");
        let end = tokio::time::Instant::now() + Duration::from_secs(60);
        println!("Waiting for a one-to-one test call in Discord.");
        loop {
            let value = discord.selected_channel(Duration::from_secs(1)).await?;
            if value["type"].as_u64() == Some(1) {
                let peer = value["voice_states"].as_array().and_then(|states| {
                    states.iter().find(|state| {
                        state["user"]["id"]
                            .as_str()
                            .is_some_and(|id| id != account.id)
                    })
                });
                if let Some(peer) = peer {
                    let user = &peer["user"];
                    println!("Discord confirmed a private voice session and another participant. Display name available: {}. Custom avatar available: {}.",
                        user["global_name"].is_string() || user["username"].is_string(),
                        user["avatar"].is_string());
                    break;
                }
            }
            if tokio::time::Instant::now() >= end {
                bail!("No private voice session with a second participant was observed");
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    if watch {
        discord.subscribe_voice_settings().await?;
        println!("Watching for changes made in Discord for 30 seconds.");
        if let Ok(result) =
            tokio::time::timeout(Duration::from_secs(30), watch_voice_settings(&mut discord)).await
        {
            result?;
        }
    }
    Ok(())
}

#[cfg(windows)]
async fn check_incoming_notifications(
    discord: &mut rpc::Rpc<tokio::net::windows::named_pipe::NamedPipeClient>,
    account: String,
) -> Result<()> {
    use tokio::time::{timeout_at, Instant};

    let start = discord.begin_notification_observation(account).await?;
    println!("Discord acknowledged the NOTIFICATION_CREATE subscription.");
    discord.subscribe_channel_selection().await?;
    println!("Discord acknowledged the VOICE_CHANNEL_SELECT subscription.");
    let selected = discord.selected_channel(Duration::from_secs(2)).await?;
    println!(
        "Initial voice channel ID present: {}.",
        selected["id"].is_string()
    );
    drop(selected);
    println!("Ready to observe. From the test accounts, exercise ringing, cancellation, answering, and ordinary messages.");
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut notifications = 0;
    let mut sample_until = start;
    let mut next_sample = start;
    let mut previous_sample = None;
    while Instant::now() < deadline {
        let sample_due = next_sample < sample_until && next_sample < deadline;
        let wait_until = if sample_due { next_sample } else { deadline };
        let Ok(observation) = timeout_at(wait_until, discord.next_notification_observation()).await
        else {
            if !sample_due || Instant::now() >= deadline {
                break;
            }
            match discord.sample_call_channel().await {
                Ok(Some(sample)) => {
                    if previous_sample.as_ref() != Some(&sample) {
                        println!("+{} ms GET_CHANNEL {sample:?}", start.elapsed().as_millis());
                    }
                    if sample.call_end_time_present {
                        sample_until = start;
                    }
                    previous_sample = Some(sample);
                    next_sample = Instant::now() + Duration::from_secs(1);
                }
                Ok(None) => sample_until = start,
                Err(error) => {
                    println!("GET_CHANNEL unavailable: {error:#}.");
                    sample_until = start;
                }
            }
            continue;
        };
        let observation = observation?;
        if matches!(
            observation.event,
            rpc::ObservedEvent::NotificationCreate { .. }
        ) {
            notifications += 1;
        }
        if matches!(
            observation.event,
            rpc::ObservedEvent::NotificationCreate {
                message_kind: rpc::MessageKind::Call,
                author_is_self: Some(false),
                call_end_time_present: false,
                ..
            }
        ) {
            next_sample = Instant::now();
            sample_until = next_sample + Duration::from_secs(30);
            previous_sample = None;
        }
        println!(
            "+{} ms {:?}",
            observation.elapsed.as_millis(),
            observation.event
        );
        if let Some(result) = discord.subscribe_call_updates().await {
            match result {
                Ok(()) => println!("Discord acknowledged MESSAGE_UPDATE for the test channel."),
                Err(error) => println!("Test channel MESSAGE_UPDATE unavailable: {error:#}."),
            }
        }
    }
    println!("Observation window ended. NOTIFICATION_CREATE events: {notifications}.");
    Ok(())
}

#[cfg(windows)]
async fn watch_voice_settings(
    discord: &mut rpc::Rpc<tokio::net::windows::named_pipe::NamedPipeClient>,
) -> Result<()> {
    loop {
        print_settings(&discord.next_voice_update().await?);
    }
}

#[cfg(windows)]
fn print_settings(settings: &rpc::VoiceSettings) {
    println!(
        "Discord voice settings: mute={}, deaf={}, push_to_talk={}",
        settings.mute,
        settings.deaf,
        settings.is_push_to_talk()
    );
}
