use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, WriteHalf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use crate::error::ClientError;

const IPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const IPC_CONNECT_POLL: Duration = Duration::from_millis(50);
const IPC_COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MPV_GRACEFUL_QUIT_TIMEOUT: Duration = Duration::from_secs(2);

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

const OBS_PAUSE: u64 = 1;
const OBS_VOLUME: u64 = 2;
const OBS_DURATION: u64 = 3;
const OBS_TIME_POS: u64 = 4;

static PIPE_COUNTER: AtomicU64 = AtomicU64::new(1);

type PendingReplies = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Observed `mpv` property updates delivered over JSON IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvProperty {
    Pause(bool),
    Volume(u8),
    Duration(Option<u64>),
    TimePos(Option<u64>),
}

/// Asynchronous events emitted by `mpv` over JSON IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpvEvent {
    StartFile {
        playlist_entry_id: Option<i64>,
    },
    FileLoaded,
    EndFile {
        reason: String,
        file_error: Option<String>,
        playlist_entry_id: Option<i64>,
    },
    LogMessage {
        prefix: String,
        level: String,
        text: String,
    },
    PropertyChange(MpvProperty),
    Shutdown,
    Disconnected,
}

/// Manages a headless `mpv.exe` subprocess and communicates with it via Windows Named Pipe JSON IPC.
pub struct MpvClient {
    child: Child,
    writer: Mutex<WriteHalf<NamedPipeClient>>,
    pending_replies: PendingReplies,
    next_request_id: AtomicU64,
    reader_task: Option<JoinHandle<()>>,
    is_shutdown: bool,
}

impl MpvClient {
    /// Spawns `mpv.exe` with low-RAM audio-only flags and connects to its Windows named pipe IPC server.
    pub async fn spawn() -> Result<(Self, mpsc::UnboundedReceiver<MpvEvent>), ClientError> {
        let pipe_name = format!(
            r"\\.\pipe\ytm-client-{}-{}",
            std::process::id(),
            PIPE_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let ipc_arg = format!("--input-ipc-server={pipe_name}");

        let mut cmd = Command::new("mpv.exe");
        cmd.args([
            "--no-video",
            "--idle",
            "--demuxer-max-bytes=15MiB",
            "--no-terminal",
            "--audio-display=no",
            "--cover-art-auto=no",
            "--sub-auto=no",
            "--cache-pause-initial=no",
            "--ytdl=yes",
            "--ytdl-format=bestaudio",
            "--ytdl-raw-options=no-playlist=,no-cookies=,no-cookies-from-browser=,no-check-formats=,no-warnings=",
            &ipc_arg,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(ClientError::MpvSpawn)?;

        let pipe = match connect_named_pipe(&pipe_name, &mut child).await {
            Ok(pipe) => pipe,
            Err(err) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(err);
            }
        };

        let (read_half, write_half) = tokio::io::split(pipe);
        let pending_replies: PendingReplies = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let reader_task = tokio::spawn(ipc_reader_loop(
            read_half,
            Arc::clone(&pending_replies),
            event_tx,
        ));

        let mut client = Self {
            child,
            writer: Mutex::new(write_half),
            pending_replies,
            next_request_id: AtomicU64::new(1),
            reader_task: Some(reader_task),
            is_shutdown: false,
        };

        // Subscribe to mpv/ytdl_hook/curl log messages at `info` level and observe
        // core playback properties over IPC.
        let init_result = async {
            client
                .send_command(&[json!("request_log_messages"), json!("info")])
                .await?;
            client
                .send_command(&[json!("observe_property"), json!(OBS_PAUSE), json!("pause")])
                .await?;
            client
                .send_command(&[
                    json!("observe_property"),
                    json!(OBS_VOLUME),
                    json!("volume"),
                ])
                .await?;
            client
                .send_command(&[
                    json!("observe_property"),
                    json!(OBS_DURATION),
                    json!("duration"),
                ])
                .await?;
            client
                .send_command(&[
                    json!("observe_property"),
                    json!(OBS_TIME_POS),
                    json!("time-pos"),
                ])
                .await?;
            Ok::<(), ClientError>(())
        }
        .await;

        if let Err(err) = init_result {
            client.shutdown().await;
            return Err(err);
        }

        Ok((client, event_rx))
    }

    /// Configures HTTP request headers (`user-agent` and `http-header-fields`) in `mpv`.
    pub async fn set_http_headers(
        &self,
        user_agent: Option<&str>,
        http_headers: &[(String, String)],
    ) -> Result<(), ClientError> {
        let ua = user_agent.unwrap_or("libmpv");
        self.send_command(&[json!("set_property"), json!("user-agent"), json!(ua)])
            .await?;

        let fields: Vec<String> = http_headers
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("user-agent"))
            .map(|(k, v)| format!("{k}: {v}"))
            .collect();
        self.send_command(&[
            json!("set_property"),
            json!("http-header-fields"),
            json!(fields),
        ])
        .await?;

        Ok(())
    }

    /// Loads a direct audio stream URL into `mpv` with its required HTTP headers applied first.
    pub async fn load_direct_url(
        &self,
        url: &str,
        user_agent: Option<&str>,
        http_headers: &[(String, String)],
    ) -> Result<(), ClientError> {
        self.set_http_headers(user_agent, http_headers).await?;
        self.send_command(&[json!("loadfile"), json!(url), json!("replace")])
            .await?;
        Ok(())
    }

    /// Loads a YouTube watch URL via `mpv`'s built-in `ytdl_hook`, resetting any previously
    /// applied direct-stream HTTP headers first.
    pub async fn load_url(&self, url: &str) -> Result<(), ClientError> {
        self.set_http_headers(None, &[]).await?;
        self.send_command(&[json!("loadfile"), json!(url), json!("replace")])
            .await?;
        Ok(())
    }

    /// Reads a string property from `mpv` (returns `Ok(None)` if null or non-string).
    pub async fn get_string_property(&self, name: &str) -> Result<Option<String>, ClientError> {
        let val = self
            .send_command(&[json!("get_property"), json!(name)])
            .await?;
        Ok(val.as_str().map(ToString::to_string))
    }

    /// Reads a string-list property from `mpv` (such as `http-header-fields`).
    pub async fn get_string_list_property(&self, name: &str) -> Result<Vec<String>, ClientError> {
        let val = self
            .send_command(&[json!("get_property"), json!(name)])
            .await?;
        Ok(val
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Stops current playback while keeping `mpv` alive in `--idle` mode.
    pub async fn stop(&self) -> Result<(), ClientError> {
        self.send_command(&[json!("stop")]).await?;
        Ok(())
    }

    /// Pauses playback.
    pub async fn pause(&self) -> Result<(), ClientError> {
        self.send_command(&[json!("set_property"), json!("pause"), json!(true)])
            .await?;
        Ok(())
    }

    /// Resumes playback.
    pub async fn resume(&self) -> Result<(), ClientError> {
        self.send_command(&[json!("set_property"), json!("pause"), json!(false)])
            .await?;
        Ok(())
    }

    /// Sets playback volume (0-100).
    pub async fn set_volume(&self, volume: u8) -> Result<(), ClientError> {
        if volume > 100 {
            return Err(ClientError::InvalidVolume(volume));
        }
        self.send_command(&[json!("set_property"), json!("volume"), json!(volume)])
            .await?;
        Ok(())
    }

    /// Seeks relative to the current playback position (positive = forward, negative = backward).
    pub async fn seek_relative(&self, seconds: f64) -> Result<(), ClientError> {
        self.send_command(&[json!("seek"), json!(seconds), json!("relative")])
            .await?;
        Ok(())
    }

    /// Seeks to an absolute timestamp in seconds.
    pub async fn seek_absolute(&self, seconds: f64) -> Result<(), ClientError> {
        let clamped = seconds.max(0.0);
        self.send_command(&[json!("seek"), json!(clamped), json!("absolute")])
            .await?;
        Ok(())
    }

    /// Cleanly terminates `mpv.exe`: first requests IPC `quit`, then force-kills if it does not exit promptly.
    pub async fn shutdown(&mut self) {
        if self.is_shutdown {
            return;
        }
        self.is_shutdown = true;

        // Best-effort graceful quit over IPC.
        let _ = timeout(
            Duration::from_millis(500),
            self.send_command(&[json!("quit")]),
        )
        .await;

        let exited_cleanly = matches!(
            timeout(MPV_GRACEFUL_QUIT_TIMEOUT, self.child.wait()).await,
            Ok(Ok(_))
        );

        if !exited_cleanly {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }

        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
    }

    async fn send_command(&self, command: &[Value]) -> Result<Value, ClientError> {
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let cmd_name = command
            .first()
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();

        let payload = json!({
            "command": command,
            "request_id": request_id,
        });
        let mut serialized =
            serde_json::to_string(&payload).map_err(|e| ClientError::MpvIpc(e.to_string()))?;
        serialized.push('\n');

        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending_replies.lock().await;
            pending.insert(request_id, tx);
        }

        let write_result = {
            let mut writer = self.writer.lock().await;
            let res = writer.write_all(serialized.as_bytes()).await;
            if res.is_ok() {
                writer.flush().await
            } else {
                res
            }
        };

        if let Err(err) = write_result {
            let mut pending = self.pending_replies.lock().await;
            pending.remove(&request_id);
            return Err(ClientError::MpvIpc(format!(
                "failed to write command '{cmd_name}': {err}"
            )));
        }

        match timeout(IPC_COMMAND_TIMEOUT, rx).await {
            Ok(Ok(Ok(data))) => Ok(data),
            Ok(Ok(Err(error))) => Err(ClientError::MpvCommandRejected {
                command: cmd_name,
                error,
            }),
            Ok(Err(_)) => Err(ClientError::MpvIpc(format!(
                "IPC connection closed before reply to '{cmd_name}'"
            ))),
            Err(_) => {
                let mut pending = self.pending_replies.lock().await;
                pending.remove(&request_id);
                Err(ClientError::MpvIpc(format!(
                    "timed out waiting for mpv reply to '{cmd_name}'"
                )))
            }
        }
    }
}

impl Drop for MpvClient {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if !self.is_shutdown {
            let _ = self.child.start_kill();
        }
    }
}

async fn connect_named_pipe(
    pipe_name: &str,
    child: &mut Child,
) -> Result<NamedPipeClient, ClientError> {
    let deadline = Instant::now() + IPC_CONNECT_TIMEOUT;

    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(ClientError::MpvIpcConnect(format!(
                "mpv.exe exited prematurely with status {status}"
            )));
        }

        match ClientOptions::new().open(pipe_name) {
            Ok(client) => return Ok(client),
            Err(err)
                if matches!(
                    err.raw_os_error(),
                    Some(ERROR_FILE_NOT_FOUND) | Some(ERROR_PIPE_BUSY)
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err(ClientError::MpvIpcConnect(format!(
                        "timed out waiting for mpv named pipe '{pipe_name}': {err}"
                    )));
                }
                sleep(IPC_CONNECT_POLL).await;
            }
            Err(err) => {
                return Err(ClientError::MpvIpcConnect(format!(
                    "failed to open named pipe '{pipe_name}': {err}"
                )));
            }
        }
    }
}

async fn ipc_reader_loop(
    read_half: tokio::io::ReadHalf<NamedPipeClient>,
    pending_replies: PendingReplies,
    event_tx: mpsc::UnboundedSender<MpvEvent>,
) {
    let mut lines = BufReader::new(read_half).lines();
    let mut last_time_pos: Option<Option<u64>> = None;

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // Command response message.
        if let Some(request_id) = msg.get("request_id").and_then(Value::as_u64) {
            let error = msg
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let response = if error == "success" {
                Ok(msg.get("data").cloned().unwrap_or(Value::Null))
            } else {
                Err(error.to_string())
            };

            let mut pending = pending_replies.lock().await;
            if let Some(tx) = pending.remove(&request_id) {
                let _ = tx.send(response);
            }
            continue;
        }

        // Asynchronous mpv event message.
        if let Some(event_name) = msg.get("event").and_then(Value::as_str)
            && let Some(event) = parse_mpv_event(event_name, &msg)
        {
            // Deduplicate `time-pos` to integer-second transitions so audio-frame
            // frequency updates (~30-50 Hz) don't flood the event channel.
            if let MpvEvent::PropertyChange(MpvProperty::TimePos(sec)) = &event {
                if last_time_pos == Some(*sec) {
                    continue;
                }
                last_time_pos = Some(*sec);
            }

            let _ = event_tx.send(event);
        }
    }

    // Wake any callers waiting for command replies so they don't hang until timeout.
    {
        let mut pending = pending_replies.lock().await;
        pending.clear();
    }
    let _ = event_tx.send(MpvEvent::Disconnected);
}

fn parse_mpv_event(event_name: &str, msg: &Value) -> Option<MpvEvent> {
    match event_name {
        "start-file" => Some(MpvEvent::StartFile {
            playlist_entry_id: msg.get("playlist_entry_id").and_then(Value::as_i64),
        }),
        "file-loaded" => Some(MpvEvent::FileLoaded),
        "end-file" => Some(MpvEvent::EndFile {
            reason: msg
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            file_error: msg
                .get("file_error")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            playlist_entry_id: msg.get("playlist_entry_id").and_then(Value::as_i64),
        }),
        "log-message" => Some(MpvEvent::LogMessage {
            prefix: msg
                .get("prefix")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            level: msg
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            text: msg
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        "property-change" => parse_property_change(msg).map(MpvEvent::PropertyChange),
        "shutdown" => Some(MpvEvent::Shutdown),
        _ => None,
    }
}

fn parse_property_change(msg: &Value) -> Option<MpvProperty> {
    let id = msg.get("id").and_then(Value::as_u64)?;
    let data = msg.get("data");

    match id {
        OBS_PAUSE => data.and_then(Value::as_bool).map(MpvProperty::Pause),
        OBS_VOLUME => data
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| MpvProperty::Volume(v.round().clamp(0.0, 100.0) as u8)),
        OBS_DURATION => match data {
            None | Some(Value::Null) => Some(MpvProperty::Duration(None)),
            Some(val) => val
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| MpvProperty::Duration(Some(v.round() as u64))),
        },
        OBS_TIME_POS => match data {
            None | Some(Value::Null) => Some(MpvProperty::TimePos(None)),
            Some(val) => val
                .as_f64()
                .filter(|v| v.is_finite() && *v >= 0.0)
                .map(|v| MpvProperty::TimePos(Some(v.floor() as u64))),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_property_change_events() {
        let pause_msg = json!({"event": "property-change", "id": OBS_PAUSE, "name": "pause", "data": true});
        assert_eq!(
            parse_mpv_event("property-change", &pause_msg),
            Some(MpvEvent::PropertyChange(MpvProperty::Pause(true)))
        );

        let vol_msg = json!({"event": "property-change", "id": OBS_VOLUME, "name": "volume", "data": 72.6});
        assert_eq!(
            parse_mpv_event("property-change", &vol_msg),
            Some(MpvEvent::PropertyChange(MpvProperty::Volume(73)))
        );

        let dur_msg = json!({"event": "property-change", "id": OBS_DURATION, "name": "duration", "data": 214.7});
        assert_eq!(
            parse_mpv_event("property-change", &dur_msg),
            Some(MpvEvent::PropertyChange(MpvProperty::Duration(Some(215))))
        );

        let pos_msg = json!({"event": "property-change", "id": OBS_TIME_POS, "name": "time-pos", "data": 42.9});
        assert_eq!(
            parse_mpv_event("property-change", &pos_msg),
            Some(MpvEvent::PropertyChange(MpvProperty::TimePos(Some(42))))
        );

        let cleared_pos = json!({"event": "property-change", "id": OBS_TIME_POS, "name": "time-pos"});
        assert_eq!(
            parse_mpv_event("property-change", &cleared_pos),
            Some(MpvEvent::PropertyChange(MpvProperty::TimePos(None)))
        );
    }
}
