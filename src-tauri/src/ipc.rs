//! JARVIS IPC Client
//!
//! Runs a background thread that connects to the JARVIS daemon.
//! Unix: connects via Unix domain socket.
//! Windows: reads a `.port` file, connects via TCP to 127.0.0.1 and sends the
//!          `.token` handshake line the daemon authenticates loopback peers by.
//! Auto-reconnects every 2s on disconnect.
//!
//! IPC thread  -> Qt thread : event_rx  (mpsc Receiver<IpcEvent>)
//! Qt thread   -> IPC thread: command_tx (mpsc Sender<IpcCommand>)

use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
type IpcStream = UnixStream;

use std::net::TcpStream;
#[cfg(windows)]
type IpcStream = TcpStream;

const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const COMMAND_POLL: Duration = Duration::from_millis(50);

fn default_socket_path() -> String {
    let dir = jarvis_data_dir();
    format!("{}{}{}", dir, std::path::MAIN_SEPARATOR, "jarvis.sock")
}

/// Mirrors Project-JARVIS's per-platform data_dir() so sockets land in the
/// same directory the daemon uses.
pub fn jarvis_data_dir() -> String {
    if let Ok(d) = std::env::var("JARVIS_DATA_DIR") {
        return d;
    }
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var("XDG_DATA_HOME").unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
            format!("{}/.local/share", home)
        });
        format!("{}/jarvis", base)
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        format!("{}/Library/Application Support/jarvis", home)
    }
    #[cfg(windows)]
    {
        let base = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| {
            let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Default".into());
            format!("{}\\AppData\\Local", home)
        });
        format!("{}\\jarvis", base)
    }
}

pub fn socket_path() -> String {
    std::env::var("JARVIS_SOCKET").unwrap_or_else(|_| default_socket_path())
}

#[cfg(unix)]
fn connect_to_daemon() -> std::io::Result<IpcStream> {
    IpcStream::connect(socket_path())
}

#[cfg(windows)]
fn connect_to_daemon() -> std::io::Result<IpcStream> {
    connect_tcp_with_token(&socket_path())
}

/// Reads the daemon's per-startup handshake token from `<path>.token`.
///
/// Missing, unreadable and empty all collapse to `None`: each means this
/// client has nothing to present, and the daemon is the side that decides
/// whether that is fatal.
fn startup_token(path: &str) -> Option<String> {
    let token = std::fs::read_to_string(format!("{}.token", path)).ok()?;
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// The Windows transport: loopback TCP on the port the daemon publishes in
/// `<path>.port`, plus the token handshake that stands in for the peer
/// credentials loopback does not have.
///
/// The token goes out here, on the freshly connected stream, because the
/// daemon blocks on that one line for 5s before honoring anything else -- by
/// the time the caller has cloned reader and writer halves it is too late.
///
/// Compiled on every platform, not just Windows, so the tests can drive the
/// real thing over loopback instead of leaving it to a compile-only CI job.
#[cfg_attr(not(windows), allow(dead_code))]
fn connect_tcp_with_token(path: &str) -> std::io::Result<TcpStream> {
    let port_file = format!("{}.port", path);
    let port: u16 = std::fs::read_to_string(&port_file)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e))?
        .trim()
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    if let Some(token) = startup_token(path) {
        stream.write_all(format!("{}\n", token).as_bytes())?;
        stream.flush()?;
    }
    Ok(stream)
}

#[derive(Debug, Clone)]
pub enum IpcEvent {
    Connected,
    Disconnected,
    State(String),
    ResponseChunk {
        content: String,
        done: bool,
        /// One sentence of what JARVIS is about to do (Project-JARVIS#273),
        /// not the answer: the turn goes on after it.
        comment: bool,
        /// A slash command's reply (`/sessions`, `/context`): its rows and
        /// tables are drawn as written, not as markdown.
        command: bool,
    },
    /// What JARVIS is doing at this moment (Project-JARVIS#267).
    Activity(String),
    /// What the user said on another screen, in the TUI or aloud:
    /// `{content, at, attachments?}`. This app draws its own messages when it
    /// sends them.
    UserMessage(serde_json::Value),
    /// A file this connection uploaded is in (`upload_done`), whole:
    /// `{upload, attachment: {id, name, kind, mime, size}}`.
    UploadDone(serde_json::Value),
    /// That upload failed (`upload_error`), whole: `{upload, message}`.
    UploadError(serde_json::Value),
    /// A start, update or end of something JARVIS did (Project-JARVIS#271),
    /// passed to the page as the daemon sent it.
    Action(serde_json::Value),
    /// The daemon's health check: its `sections`.
    Health(serde_json::Value),
    /// What JARVIS is doing now, as `list_work` describes it.
    Work(serde_json::Value),
    /// A message type this app does not know. The protocol grows; an unknown
    /// type is no error.
    Ignored,
    WakeWordDetected,
    ConfirmationRequest {
        id: String,
        tool_names: Vec<String>,
    },
    ConfirmationList(Vec<serde_json::Value>),
    /// The daemon's reply to a request, and which request it answers (`for`):
    /// a stop's says what stopped and what still runs.
    Ack {
        message: String,
        for_request: Option<String>,
    },
    /// A setting changed (`value` typed as JARVIS applied it), from any client.
    ConfigUpdated {
        key: String,
        value: serde_json::Value,
    },
    ConfigError {
        key: String,
        message: String,
    },
    Error(String),
    SessionList(Vec<serde_json::Value>),
    SessionSwitched {
        session: serde_json::Value,
        messages: Vec<serde_json::Value>,
    },
    SessionError(String),
    /// Every setting JARVIS can change while it runs, with its current
    /// value: the list the TUI's settings window draws too.
    Settings(Vec<serde_json::Value>),
    ProviderList(Vec<serde_json::Value>),
    ProviderError(String),
    /// Models an Ollama server offers (`model_list`), whole, with its `error`
    /// when the server could not be asked.
    ModelList(serde_json::Value),
    /// One step of a model download (`model_pull`), whole.
    ModelPull(serde_json::Value),
    ClientList(Vec<String>),
    /// JARVIS asks for the sudo password (`password_request`, Project-JARVIS
    /// #310), whole: id, the command sudo will run, which try it is.
    PasswordRequest(serde_json::Value),
    /// That request ended (`password_request_done`): answered, cancelled,
    /// or sudo gave up.
    PasswordDone(serde_json::Value),
    DaemonShutdown {
        state: String,
        goals: Vec<serde_json::Value>,
        session_id: Option<String>,
        timestamp: f64,
    },
}

#[derive(Debug)]
pub enum IpcCommand {
    /// `attachments`: ids from this connection's `upload_done`s.
    SendMessage {
        content: String,
        attachments: Vec<String>,
    },
    /// A piece of a file's bytes, base64; `name` and `size` go with seq 0.
    UploadChunk {
        upload: String,
        seq: u64,
        data: String,
        last: bool,
        name: Option<String>,
        size: Option<u64>,
    },
    /// A file removed before it was sent: JARVIS drops its upload.
    UploadCancel {
        upload: String,
    },
    StartListening,
    StopListening,
    StopStream,
    ConfirmationResponse {
        id: String,
        approved: bool,
    },
    ListConfirmations,
    ApproveConfirmation {
        id: String,
    },
    /// Approve, and allow the card's calls for the rest of the chat
    /// (Project-JARVIS#353); the daemon grants it only where the card offers it.
    AllowConfirmationForChat {
        id: String,
    },
    DenyConfirmation {
        id: String,
    },
    PartialApproveConfirmation {
        id: String,
        approved_indices: Vec<usize>,
    },
    /// The ids the permission panel shows: a request that came in after it
    /// was drawn is not approved with them.
    ApproveAllConfirmations {
        ids: Vec<String>,
    },
    ListSessions,
    CreateSession {
        title: Option<String>,
    },
    SwitchSession {
        id: String,
    },
    RenameSession {
        id: String,
        title: String,
    },
    DeleteSession {
        id: String,
    },
    GetSettings,
    SetSetting {
        key: String,
        value: serde_json::Value,
    },
    ListProviders,
    ListModels {
        url: Option<String>,
        api_key: Option<String>,
    },
    PullModel {
        model: String,
        url: Option<String>,
        api_key: Option<String>,
    },
    AddProvider {
        ptype: String,
        model: String,
        name: Option<String>,
        url: Option<String>,
        api_key: Option<String>,
        temperature: Option<f64>,
        vision: bool,
    },
    EditProvider {
        name: String,
        fields: serde_json::Value,
    },
    RemoveProvider {
        name: String,
    },
    ListClients,
    ListPasswordRequests,
    AnswerPassword {
        id: String,
        password: Secret,
    },
    CancelPassword {
        id: String,
    },
    RequestDaemonShutdown,
    GetHealth {
        full: bool,
    },
    ListWork,
    MoveProvider {
        name: String,
        position: usize,
    },
    /// Stop JARVIS's work in the current session (Project-JARVIS#270).
    Stop,
    /// Stop, and end the session's running tasks too.
    StopAll,
    /// End one running task.
    StopTask {
        pid: i64,
    },
}

pub struct IpcClient {
    event_rx: Receiver<IpcEvent>,
    command_tx: Sender<IpcCommand>,
}

impl IpcClient {
    pub fn new() -> Self {
        let (event_tx, event_rx) = mpsc::channel::<IpcEvent>();
        let (command_tx, command_rx) = mpsc::channel::<IpcCommand>();

        thread::Builder::new()
            .name("jarvis-ipc".into())
            .spawn(move || ipc_thread(event_tx, command_rx))
            .expect("failed to spawn IPC thread");

        Self {
            event_rx,
            command_tx,
        }
    }

    pub fn try_recv(&self) -> Option<IpcEvent> {
        match self.event_rx.try_recv() {
            Ok(event) => Some(event),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(IpcEvent::Disconnected),
        }
    }

    pub fn send_message(&self, content: String, attachments: Vec<String>) {
        let _ = self.command_tx.send(IpcCommand::SendMessage {
            content,
            attachments,
        });
    }

    pub fn upload_chunk(
        &self,
        upload: String,
        seq: u64,
        data: String,
        last: bool,
        name: Option<String>,
        size: Option<u64>,
    ) {
        let _ = self.command_tx.send(IpcCommand::UploadChunk {
            upload,
            seq,
            data,
            last,
            name,
            size,
        });
    }

    pub fn upload_cancel(&self, upload: String) {
        let _ = self.command_tx.send(IpcCommand::UploadCancel { upload });
    }

    pub fn start_listening(&self) {
        let _ = self.command_tx.send(IpcCommand::StartListening);
    }

    pub fn stop_listening(&self) {
        let _ = self.command_tx.send(IpcCommand::StopListening);
    }

    pub fn stop_stream(&self) {
        let _ = self.command_tx.send(IpcCommand::StopStream);
    }

    pub fn confirmation_response(&self, id: String, approved: bool) {
        let _ = self
            .command_tx
            .send(IpcCommand::ConfirmationResponse { id, approved });
    }

    pub fn list_confirmations(&self) {
        let _ = self.command_tx.send(IpcCommand::ListConfirmations);
    }

    pub fn approve_confirmation(&self, id: String) {
        let _ = self.command_tx.send(IpcCommand::ApproveConfirmation { id });
    }

    pub fn allow_confirmation_for_chat(&self, id: String) {
        let _ = self
            .command_tx
            .send(IpcCommand::AllowConfirmationForChat { id });
    }

    pub fn deny_confirmation(&self, id: String) {
        let _ = self.command_tx.send(IpcCommand::DenyConfirmation { id });
    }

    /// Approve only the listed items of a batch; the rest are denied (#187).
    pub fn partial_approve_confirmation(&self, id: String, approved_indices: Vec<usize>) {
        let _ = self
            .command_tx
            .send(IpcCommand::PartialApproveConfirmation {
                id,
                approved_indices,
            });
    }

    pub fn approve_all_confirmations(&self, ids: Vec<String>) {
        let _ = self
            .command_tx
            .send(IpcCommand::ApproveAllConfirmations { ids });
    }

    pub fn get_settings(&self) {
        let _ = self.command_tx.send(IpcCommand::GetSettings);
    }

    pub fn set_setting(&self, key: String, value: serde_json::Value) {
        let _ = self.command_tx.send(IpcCommand::SetSetting { key, value });
    }

    pub fn list_providers(&self) {
        let _ = self.command_tx.send(IpcCommand::ListProviders);
    }

    pub fn list_models(&self, url: Option<String>, api_key: Option<String>) {
        let _ = self
            .command_tx
            .send(IpcCommand::ListModels { url, api_key });
    }

    pub fn pull_model(&self, model: String, url: Option<String>, api_key: Option<String>) {
        let _ = self.command_tx.send(IpcCommand::PullModel {
            model,
            url,
            api_key,
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_provider(
        &self,
        ptype: String,
        model: String,
        name: Option<String>,
        url: Option<String>,
        api_key: Option<String>,
        temperature: Option<f64>,
        vision: bool,
    ) {
        let _ = self.command_tx.send(IpcCommand::AddProvider {
            ptype,
            model,
            name,
            url,
            api_key,
            temperature,
            vision,
        });
    }

    pub fn edit_provider(&self, name: String, fields: serde_json::Value) {
        let _ = self
            .command_tx
            .send(IpcCommand::EditProvider { name, fields });
    }

    pub fn remove_provider(&self, name: String) {
        let _ = self.command_tx.send(IpcCommand::RemoveProvider { name });
    }

    pub fn list_clients(&self) {
        let _ = self.command_tx.send(IpcCommand::ListClients);
    }

    pub fn list_password_requests(&self) {
        let _ = self.command_tx.send(IpcCommand::ListPasswordRequests);
    }

    pub fn answer_password(&self, id: String, password: String) {
        let _ = self.command_tx.send(IpcCommand::AnswerPassword {
            id,
            password: Secret(password),
        });
    }

    pub fn cancel_password(&self, id: String) {
        let _ = self.command_tx.send(IpcCommand::CancelPassword { id });
    }

    pub fn request_daemon_shutdown(&self) {
        let _ = self.command_tx.send(IpcCommand::RequestDaemonShutdown);
    }

    pub fn list_sessions(&self) {
        let _ = self.command_tx.send(IpcCommand::ListSessions);
    }

    pub fn create_session(&self, title: Option<String>) {
        let _ = self.command_tx.send(IpcCommand::CreateSession { title });
    }

    pub fn switch_session(&self, id: String) {
        let _ = self.command_tx.send(IpcCommand::SwitchSession { id });
    }

    pub fn rename_session(&self, id: String, title: String) {
        let _ = self
            .command_tx
            .send(IpcCommand::RenameSession { id, title });
    }

    pub fn delete_session(&self, id: String) {
        let _ = self.command_tx.send(IpcCommand::DeleteSession { id });
    }

    pub fn get_health(&self, full: bool) {
        let _ = self.command_tx.send(IpcCommand::GetHealth { full });
    }

    pub fn list_work(&self) {
        let _ = self.command_tx.send(IpcCommand::ListWork);
    }

    pub fn move_provider(&self, name: String, position: usize) {
        let _ = self
            .command_tx
            .send(IpcCommand::MoveProvider { name, position });
    }

    pub fn stop(&self) {
        let _ = self.command_tx.send(IpcCommand::Stop);
    }

    pub fn stop_all(&self) {
        let _ = self.command_tx.send(IpcCommand::StopAll);
    }

    pub fn stop_task(&self, pid: i64) {
        let _ = self.command_tx.send(IpcCommand::StopTask { pid });
    }
}

impl Default for IpcClient {
    fn default() -> Self {
        Self::new()
    }
}

fn ipc_thread(event_tx: Sender<IpcEvent>, command_rx: Receiver<IpcCommand>) {
    loop {
        if let Ok(stream) = connect_to_daemon() {
            let _ = event_tx.send(IpcEvent::Connected);
            run_connected(&stream, &event_tx, &command_rx);
            let _ = event_tx.send(IpcEvent::Disconnected);
        }

        // The client dropped its sender: nothing will ever ask again, so stop
        // reconnecting instead of spinning for the life of the process.
        if let Err(TryRecvError::Disconnected) = command_rx.try_recv() {
            return;
        }

        thread::sleep(RECONNECT_DELAY);
    }
}

fn run_connected(
    stream: &IpcStream,
    event_tx: &Sender<IpcEvent>,
    command_rx: &Receiver<IpcCommand>,
) {
    let read_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("jarvis-ipc: clone failed: {e}");
            return;
        }
    };

    let (read_tx, read_rx) = mpsc::channel::<Option<IpcEvent>>();
    thread::Builder::new()
        .name("jarvis-ipc-reader".into())
        .spawn(move || {
            let reader = BufReader::new(read_stream);
            for line in reader.lines() {
                match line {
                    Ok(l) if !l.is_empty() => {
                        if read_tx.send(Some(parse_daemon_message(&l))).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = read_tx.send(None);
                        break;
                    }
                }
            }
        })
        .expect("failed to spawn reader thread");

    let mut write_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("jarvis-ipc: write clone failed: {e}");
            return;
        }
    };

    // Name this client for list_clients, and ask for the pushed events the
    // page shows; the daemon sends them only to clients that ask.
    let hello = format!("{}\n", hello_message());
    if write_stream.write_all(hello.as_bytes()).is_err() {
        return;
    }

    loop {
        loop {
            match read_rx.try_recv() {
                Ok(Some(event)) => {
                    if event_tx.send(event).is_err() {
                        return;
                    }
                }
                Ok(None) => return,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        match command_rx.recv_timeout(COMMAND_POLL) {
            Ok(IpcCommand::SendMessage {
                content,
                attachments,
            }) => {
                let mut msg = serde_json::json!({"type":"message","content":content});
                if !attachments.is_empty() {
                    msg["attachments"] = attachments.into();
                }
                if write_stream
                    .write_all(format!("{msg}\n").as_bytes())
                    .is_err()
                {
                    return;
                }
            }
            Ok(IpcCommand::UploadChunk {
                upload,
                seq,
                data,
                last,
                name,
                size,
            }) => {
                let mut msg = serde_json::json!({
                    "type": "upload_chunk",
                    "upload": upload,
                    "seq": seq,
                    "data": data,
                    "last": last,
                });
                if let Some(name) = name {
                    msg["name"] = name.into();
                }
                if let Some(size) = size {
                    msg["size"] = size.into();
                }
                if write_stream
                    .write_all(format!("{msg}\n").as_bytes())
                    .is_err()
                {
                    return;
                }
            }
            Ok(IpcCommand::UploadCancel { upload }) => {
                let msg = serde_json::json!({"type": "upload_cancel", "upload": upload});
                if write_stream
                    .write_all(format!("{msg}\n").as_bytes())
                    .is_err()
                {
                    return;
                }
            }
            Ok(IpcCommand::StartListening) => {
                let msg = format!("{}\n", serde_json::json!({"type":"start_listening"}));
                if write_stream.write_all(msg.as_bytes()).is_err() {
                    return;
                }
            }
            Ok(IpcCommand::StopListening) => {
                let msg = format!("{}\n", serde_json::json!({"type":"stop_listening"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::StopStream) => {
                let msg = format!("{}\n", serde_json::json!({"type":"stop_stream"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ConfirmationResponse { id, approved }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"confirmation_response","id":id,"approved":approved})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListConfirmations) => {
                let msg = format!("{}\n", serde_json::json!({"type":"list_confirmations"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ApproveConfirmation { id }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"approve_confirmation","id":id})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::AllowConfirmationForChat { id }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"approve_confirmation","id":id,"for_chat":true})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::PartialApproveConfirmation {
                id,
                approved_indices,
            }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({
                        "type": "partial_approve_confirmation",
                        "id": id,
                        "approved_indices": approved_indices,
                    })
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::DenyConfirmation { id }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"deny_confirmation","id":id})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ApproveAllConfirmations { ids }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"approve_all_confirmations","ids":ids})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::GetSettings) => {
                let msg = format!("{}\n", serde_json::json!({"type":"get_settings"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::SetSetting { key, value }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"set_setting","key":key,"value":value})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListProviders) => {
                let msg = format!("{}\n", serde_json::json!({"type":"list_providers"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListModels { url, api_key }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"list_models","url":url,"api_key":api_key})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::PullModel {
                model,
                url,
                api_key,
            }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({
                        "type": "pull_model",
                        "model": model,
                        "url": url,
                        "api_key": api_key,
                    })
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::AddProvider {
                ptype,
                model,
                name,
                url,
                api_key,
                temperature,
                vision,
            }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({
                        "type": "add_provider",
                        "ptype": ptype,
                        "model": model,
                        "name": name,
                        "url": url,
                        "api_key": api_key,
                        "temperature": temperature,
                        "vision": vision,
                    })
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::EditProvider { name, fields }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"edit_provider","name":name,"fields":fields})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::RemoveProvider { name }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"remove_provider","name":name})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListClients) => {
                let msg = format!("{}\n", serde_json::json!({"type":"list_clients"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListPasswordRequests) => {
                let msg = format!("{}\n", serde_json::json!({"type":"list_password_requests"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::AnswerPassword { id, password }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"password_response","id":id,"password":password.0})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::CancelPassword { id }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"password_cancel","id":id})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::RequestDaemonShutdown) => {
                let msg = format!("{}\n", serde_json::json!({"type":"shutdown_request"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListSessions) => {
                let msg = format!("{}\n", serde_json::json!({"type":"list_sessions"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::CreateSession { title }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"create_session","title":title})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::SwitchSession { id }) => {
                let msg = format!("{}\n", serde_json::json!({"type":"switch_session","id":id}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::RenameSession { id, title }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"rename_session","id":id,"title":title})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::DeleteSession { id }) => {
                let msg = format!("{}\n", serde_json::json!({"type":"delete_session","id":id}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::GetHealth { full }) => {
                let msg = format!("{}\n", serde_json::json!({"type":"get_status","full":full}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::ListWork) => {
                let msg = format!("{}\n", serde_json::json!({"type":"list_work"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::MoveProvider { name, position }) => {
                let msg = format!(
                    "{}\n",
                    serde_json::json!({"type":"move_provider","name":name,"position":position})
                );
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::Stop) => {
                let msg = format!("{}\n", serde_json::json!({"type":"stop"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::StopAll) => {
                let msg = format!("{}\n", serde_json::json!({"type":"stop_all"}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Ok(IpcCommand::StopTask { pid }) => {
                let msg = format!("{}\n", serde_json::json!({"type":"stop_task","pid":pid}));
                let _ = write_stream.write_all(msg.as_bytes());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// The first line this app sends on every connection.
fn hello_message() -> serde_json::Value {
    serde_json::json!({
        "type": "hello",
        "label": "jarvis-app",
        "subscribe": [
            "activity",
            "action",
            "user_message",
            "password_request",
            "password_request_done",
        ],
    })
}

/// The sudo password on its way to the daemon. Its `Debug` never shows it,
/// so no log or panic message of a command can carry it.
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

fn parse_daemon_message(line: &str) -> IpcEvent {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return IpcEvent::Error(format!("invalid JSON: {line}"));
    };

    match value.get("type").and_then(|t| t.as_str()) {
        Some("state") => IpcEvent::State(
            value
                .get("state")
                .and_then(|s| s.as_str())
                .unwrap_or("idle")
                .to_string(),
        ),
        Some("response") => IpcEvent::ResponseChunk {
            content: value
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string(),
            done: value.get("done").and_then(|d| d.as_bool()).unwrap_or(true),
            comment: value
                .get("comment")
                .and_then(|c| c.as_bool())
                .unwrap_or(false),
            command: value
                .get("command")
                .and_then(|c| c.as_bool())
                .unwrap_or(false),
        },
        Some("activity") => IpcEvent::Activity(
            value
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        Some("action") => IpcEvent::Action(value),
        Some("user_message") => IpcEvent::UserMessage(value),
        Some("upload_done") => IpcEvent::UploadDone(value),
        Some("upload_error") => IpcEvent::UploadError(value),
        Some("status") => IpcEvent::Health(
            value
                .get("sections")
                .cloned()
                .unwrap_or_else(|| serde_json::json!([])),
        ),
        Some("work") => IpcEvent::Work(
            value
                .get("work")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({})),
        ),
        Some("wake_word_detected") => IpcEvent::WakeWordDetected,
        Some("confirmation_request") => IpcEvent::ConfirmationRequest {
            id: value
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            tool_names: value
                .get("tools")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|t| t.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
        },
        Some("confirmation_list") => IpcEvent::ConfirmationList(
            value
                .get("confirmations")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default(),
        ),
        Some("config_updated") => IpcEvent::ConfigUpdated {
            key: value
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            value: value
                .get("value")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
        },
        Some("config_error") => IpcEvent::ConfigError {
            key: value
                .get("key")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            message: value
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        },
        Some("ack") => IpcEvent::Ack {
            message: value
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string(),
            for_request: value
                .get("for")
                .and_then(|f| f.as_str())
                .map(str::to_string),
        },
        Some("error") => IpcEvent::Error(
            value
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("Unknown error")
                .to_string(),
        ),
        Some("session_list") => IpcEvent::SessionList(
            value
                .get("sessions")
                .and_then(|s| s.as_array())
                .cloned()
                .unwrap_or_default(),
        ),
        Some("session_switched") => IpcEvent::SessionSwitched {
            session: value
                .get("session")
                .cloned()
                .unwrap_or(serde_json::Value::Null),
            messages: value
                .get("messages")
                .and_then(|m| m.as_array())
                .cloned()
                .unwrap_or_default(),
        },
        Some("session_error") => IpcEvent::SessionError(
            value
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("Unknown session error")
                .to_string(),
        ),
        Some("settings") => IpcEvent::Settings(
            value
                .get("settings")
                .and_then(|s| s.as_array())
                .cloned()
                .unwrap_or_default(),
        ),
        Some("provider_list") => IpcEvent::ProviderList(
            value
                .get("providers")
                .and_then(|p| p.as_array())
                .cloned()
                .unwrap_or_default(),
        ),
        Some("provider_error") => IpcEvent::ProviderError(
            value
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("Unknown provider error")
                .to_string(),
        ),
        Some("model_list") => IpcEvent::ModelList(value.clone()),
        Some("model_pull") => IpcEvent::ModelPull(value.clone()),
        Some("password_request") => IpcEvent::PasswordRequest(value.clone()),
        Some("password_request_done") => IpcEvent::PasswordDone(value.clone()),
        Some("client_list") => IpcEvent::ClientList(
            value
                .get("clients")
                .and_then(|c| c.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| c.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default(),
        ),
        Some("DAEMON_SHUTDOWN") => IpcEvent::DaemonShutdown {
            state: value
                .get("state")
                .and_then(|s| s.as_str())
                .unwrap_or("idle")
                .to_string(),
            goals: value
                .get("goals")
                .and_then(|g| g.as_array())
                .cloned()
                .unwrap_or_default(),
            session_id: value
                .get("session_id")
                .and_then(|s| s.as_str())
                .map(String::from),
            timestamp: value
                .get("timestamp")
                .and_then(|t| t.as_f64())
                .unwrap_or(0.0),
        },
        Some("ping") | Some("pong") => IpcEvent::State("idle".into()),
        _ => IpcEvent::Ignored,
    }
}

// The Windows handshake, exercised on every platform. Its transport is
// loopback TCP plus two sidecar files, all of which are portable, so there is
// no reason to leave it to the compile-only Windows job (see the AF_UNIX
// module's preamble below) when Linux CI can round-trip the real connect path.
#[cfg(test)]
mod token_handshake_tests {
    use super::*;
    use std::net::TcpListener;

    fn unique_prefix(name: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "jarvis-token-test-{}-{}-{}.sock",
                name,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn publish_port(prefix: &str, listener: &TcpListener) {
        std::fs::write(
            format!("{}.port", prefix),
            listener.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
    }

    fn cleanup(prefix: &str) {
        let _ = std::fs::remove_file(format!("{}.port", prefix));
        let _ = std::fs::remove_file(format!("{}.token", prefix));
    }

    #[test]
    fn token_is_read_trimmed() {
        let prefix = unique_prefix("trimmed");
        std::fs::write(format!("{}.token", prefix), "  9f8e7d\n").unwrap();
        assert_eq!(startup_token(&prefix), Some("9f8e7d".to_string()));
        cleanup(&prefix);
    }

    #[test]
    fn missing_token_file_yields_none() {
        let prefix = unique_prefix("absent");
        assert_eq!(startup_token(&prefix), None);
    }

    #[test]
    fn blank_token_file_yields_none() {
        let prefix = unique_prefix("blank");
        std::fs::write(format!("{}.token", prefix), " \n\t").unwrap();
        assert_eq!(startup_token(&prefix), None);
        cleanup(&prefix);
    }

    // The daemon's ipc_verify_peer reads exactly one line and compares it to
    // its per-startup token before honoring anything else, so the token has to
    // be the first line on the wire and the caller's own traffic has to follow
    // it intact -- a token sent late, or one that swallows the next message,
    // both read as a failed handshake.
    #[test]
    fn token_is_the_first_line_on_the_wire() {
        let prefix = unique_prefix("handshake");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        publish_port(&prefix, &listener);
        std::fs::write(format!("{}.token", prefix), "cafebabe\n").unwrap();

        let mut client = connect_tcp_with_token(&prefix).unwrap();
        client.write_all(b"{\"type\":\"ping\"}\n").unwrap();

        let (server, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(server).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "cafebabe");
        assert_eq!(lines.next().unwrap().unwrap(), "{\"type\":\"ping\"}");

        cleanup(&prefix);
    }

    // An unreadable token file is not a client-side error: only the daemon
    // knows whether it requires one, and its rejection names the real problem.
    // What must not happen is a stray line ahead of the protocol.
    #[test]
    fn no_token_file_sends_no_handshake_line() {
        let prefix = unique_prefix("no-token");
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        publish_port(&prefix, &listener);

        let mut client = connect_tcp_with_token(&prefix).unwrap();
        client.write_all(b"{\"type\":\"ping\"}\n").unwrap();

        let (server, _) = listener.accept().unwrap();
        let mut lines = BufReader::new(server).lines();
        assert_eq!(lines.next().unwrap().unwrap(), "{\"type\":\"ping\"}");

        cleanup(&prefix);
    }
}

// What the daemon added for jarvis-app and the phone (Project-JARVIS#267):
// activity and action events, its health check and running work, and marks
// on a reply. And the rule that let them in: an unknown type is ignored, not
// shown as an error -- main.js alerts on every error.
#[cfg(test)]
mod new_message_tests {
    use super::*;

    #[test]
    fn hello_names_the_app_and_subscribes() {
        assert_eq!(
            hello_message(),
            serde_json::json!({
                "type": "hello",
                "label": "jarvis-app",
                "subscribe": [
                    "activity",
                    "action",
                    "user_message",
                    "password_request",
                    "password_request_done",
                ],
            })
        );
    }

    #[test]
    fn a_password_never_shows_in_debug_output() {
        let cmd = IpcCommand::AnswerPassword {
            id: "r1".into(),
            password: Secret("hunter2".into()),
        };
        assert!(!format!("{cmd:?}").contains("hunter2"));
    }

    #[test]
    fn password_requests_reach_the_page_whole() {
        let line = r#"{"type":"password_request","id":"r1","command":"dmcp call shell x","attempt":2,"at":1.0}"#;
        match parse_daemon_message(line) {
            IpcEvent::PasswordRequest(v) => {
                assert_eq!(v["id"], "r1");
                assert_eq!(v["attempt"], 2);
                assert_eq!(v["command"], "dmcp call shell x");
            }
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(
            r#"{"type":"password_request_done","id":"r1","outcome":"answered"}"#,
        ) {
            IpcEvent::PasswordDone(v) => assert_eq!(v["outcome"], "answered"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn what_was_said_elsewhere_is_passed_on() {
        match parse_daemon_message(
            r#"{"type":"user_message","content":"Update my system","at":1762200000.5}"#,
        ) {
            IpcEvent::UserMessage(value) => {
                assert_eq!(value["content"], "Update my system");
                assert_eq!(value["at"], 1762200000.5);
            }
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(
            r#"{"type":"user_message","content":"Read this","at":1.0,"attachments":[{"name":"report.pdf","kind":"pdf","size":2048}]}"#,
        ) {
            IpcEvent::UserMessage(value) => {
                assert_eq!(value["attachments"][0]["name"], "report.pdf");
                assert_eq!(value["attachments"][0]["kind"], "pdf");
                assert_eq!(value["attachments"][0]["size"], 2048);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn uploads_are_answered_whole() {
        match parse_daemon_message(
            r#"{"type":"upload_done","upload":"u1","attachment":{"id":"ab12","name":"a.png","kind":"image","mime":"image/png","size":10}}"#,
        ) {
            IpcEvent::UploadDone(v) => {
                assert_eq!(v["upload"], "u1");
                assert_eq!(v["attachment"]["id"], "ab12");
                assert_eq!(v["attachment"]["kind"], "image");
            }
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(
            r#"{"type":"upload_error","upload":"u2","message":"not an image or a PDF"}"#,
        ) {
            IpcEvent::UploadError(v) => {
                assert_eq!(v["upload"], "u2");
                assert_eq!(v["message"], "not an image or a PDF");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_unknown_type_is_ignored() {
        assert!(matches!(
            parse_daemon_message(r#"{"type":"something_new","x":1}"#),
            IpcEvent::Ignored
        ));
        assert!(matches!(
            parse_daemon_message(r#"{"no_type":true}"#),
            IpcEvent::Ignored
        ));
        assert!(matches!(
            parse_daemon_message("not json"),
            IpcEvent::Error(_)
        ));
    }

    #[test]
    fn a_comment_is_marked() {
        match parse_daemon_message(
            r#"{"type":"response","content":"Let me check.","done":true,"comment":true}"#,
        ) {
            IpcEvent::ResponseChunk { comment, done, .. } => assert!(comment && done),
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(r#"{"type":"response","content":"Done.","done":true}"#) {
            IpcEvent::ResponseChunk {
                comment, command, ..
            } => assert!(!comment && !command),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_command_reply_is_marked() {
        match parse_daemon_message(
            r#"{"type":"response","content":"* 1a2b  Chat\n  3c4d  Other","done":true,"command":true}"#,
        ) {
            IpcEvent::ResponseChunk {
                content,
                command,
                comment,
                ..
            } => {
                assert!(command && !comment);
                assert_eq!(content, "* 1a2b  Chat\n  3c4d  Other");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn activity_actions_health_and_work() {
        match parse_daemon_message(r#"{"type":"activity","text":"Searching…","kind":"dispatch"}"#)
        {
            IpcEvent::Activity(text) => assert_eq!(text, "Searching…"),
            other => panic!("{other:?}"),
        }
        let action =
            r#"{"type":"action","phase":"end","id":"tool:7","status":"ok","output":"3.14"}"#;
        match parse_daemon_message(action) {
            IpcEvent::Action(value) => {
                assert_eq!(value["id"], "tool:7");
                assert_eq!(value["output"], "3.14");
            }
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(
            r#"{"type":"status","full":false,"sections":[{"title":"Engines","checks":[]}]}"#,
        ) {
            IpcEvent::Health(sections) => assert_eq!(sections[0]["title"], "Engines"),
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(r#"{"type":"model_list","models":[{"name":"a"}]}"#) {
            IpcEvent::ModelList(v) => assert_eq!(v["models"][0]["name"], "a"),
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(r#"{"type":"model_pull","model":"a","done":true}"#) {
            IpcEvent::ModelPull(v) => assert_eq!(v["done"], true),
            other => panic!("{other:?}"),
        }
        match parse_daemon_message(r#"{"type":"work","work":{"tasks":[],"thinking":1}}"#) {
            IpcEvent::Work(work) => assert_eq!(work["thinking"], 1),
            other => panic!("{other:?}"),
        }
    }
}

// These drive a real AF_UNIX socket, so they are Unix-only: on Windows the
// transport is TCP-on-localhost plus a port file (see connect_to_daemon's
// cfg(windows) arm), which this harness does not stand up. Its connect and
// handshake are covered portably by token_handshake_tests above; what stays
// uncovered on Windows is the IpcClient thread pair running over that
// transport -- a known gap, and the reason the Windows CI job still earns its
// place is that the break which shipped here before (the time/cookie pin) was
// a compile break.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::os::unix::net::UnixStream as TestUnixStream;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    // JARVIS_SOCKET is a process-global env var, but cargo test runs #[test]
    // functions concurrently on separate threads within the same process --
    // two real-socket tests mutating it at once race (one test's IpcClient
    // reads the other's path) and hang forever waiting on a connection that
    // never arrives. Every test that touches JARVIS_SOCKET must hold this
    // for its full duration, not just around the set/remove calls.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn unique_sock_path(name: &str) -> String {
        format!(
            "/tmp/jarvis-ipc-test-{}-{}-{}.sock",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    fn read_line(reader: &mut BufReader<TestUnixStream>) -> serde_json::Value {
        let mut buf = String::new();
        reader.read_line(&mut buf).unwrap();
        serde_json::from_str(buf.trim_end()).unwrap()
    }

    fn wait_for_event(client: &IpcClient, pred: impl Fn(&IpcEvent) -> bool) -> IpcEvent {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(ev) = client.try_recv() {
                if pred(&ev) {
                    return ev;
                }
            }
            if Instant::now() > deadline {
                panic!("timed out waiting for expected IpcEvent");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // Attachments: a message carries upload ids only when it has some, and a
    // file goes up in chunks whose seq 0 alone names it; JARVIS answers once.
    #[test]
    fn attachments_round_trip_over_real_socket() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = unique_sock_path("attachments");
        let _ = std::fs::remove_file(&path);
        std::env::set_var("JARVIS_SOCKET", &path);

        let listener = UnixListener::bind(&path).unwrap();
        let client = IpcClient::new();

        let (stream, _) = listener.accept().unwrap();
        let mut write_half = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);

        wait_for_event(&client, |e| matches!(e, IpcEvent::Connected));
        assert_eq!(read_line(&mut reader), hello_message());

        client.send_message("hello".into(), vec![]);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "message", "content": "hello"})
        );
        client.send_message("".into(), vec!["ab12".into(), "cd34".into()]);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "message", "content": "", "attachments": ["ab12", "cd34"]})
        );

        client.upload_chunk(
            "u1".into(),
            0,
            "iVBORw0K".into(),
            false,
            Some("a.png".into()),
            Some(40000),
        );
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({
                "type": "upload_chunk", "upload": "u1", "seq": 0, "data": "iVBORw0K",
                "last": false, "name": "a.png", "size": 40000,
            })
        );
        client.upload_chunk("u1".into(), 1, "AAAA".into(), true, None, None);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "upload_chunk", "upload": "u1", "seq": 1, "data": "AAAA", "last": true})
        );
        client.upload_cancel("u2".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "upload_cancel", "upload": "u2"})
        );

        write_half
            .write_all(
                b"{\"type\":\"upload_done\",\"upload\":\"u1\",\"attachment\":\
                   {\"id\":\"ab12\",\"name\":\"a.png\",\"kind\":\"image\",\"mime\":\"image/png\",\"size\":40000}}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::UploadDone(_))) {
            IpcEvent::UploadDone(v) => {
                assert_eq!(v["upload"], "u1");
                assert_eq!(v["attachment"]["size"], 40000);
            }
            _ => unreachable!(),
        }
        write_half
            .write_all(b"{\"type\":\"upload_error\",\"upload\":\"u2\",\"message\":\"too big\"}\n")
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::UploadError(_))) {
            IpcEvent::UploadError(v) => assert_eq!(v["message"], "too big"),
            _ => unreachable!(),
        }

        std::env::remove_var("JARVIS_SOCKET");
        let _ = std::fs::remove_file(&path);
    }

    // Project-JARVIS#270: the stops, and the ack that says what a stop did.
    #[test]
    fn stop_commands_round_trip_over_real_socket() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = unique_sock_path("stop");
        let _ = std::fs::remove_file(&path);
        std::env::set_var("JARVIS_SOCKET", &path);

        let listener = UnixListener::bind(&path).unwrap();
        let client = IpcClient::new();

        let (stream, _) = listener.accept().unwrap();
        let mut write_half = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);

        wait_for_event(&client, |e| matches!(e, IpcEvent::Connected));
        assert_eq!(read_line(&mut reader), hello_message());

        client.stop();
        assert_eq!(read_line(&mut reader), serde_json::json!({"type": "stop"}));
        client.stop_all();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "stop_all"})
        );
        client.stop_task(7);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "stop_task", "pid": 7})
        );

        write_half
            .write_all(
                b"{\"type\":\"ack\",\"for\":\"stop_task\",\
                   \"message\":\"Stopped run_job (shell): sleep 300.\"}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::Ack { .. })) {
            IpcEvent::Ack {
                message,
                for_request,
            } => {
                assert_eq!(message, "Stopped run_job (shell): sleep 300.");
                assert_eq!(for_request.as_deref(), Some("stop_task"));
            }
            _ => unreachable!(),
        }

        std::env::remove_var("JARVIS_SOCKET");
        let _ = std::fs::remove_file(&path);
    }

    // Exercises the real IpcClient background threads end-to-end over an
    // actual Unix socket -- not a mock -- so it catches wire-format drift
    // between this client and jarvis's confirmation-query protocol.
    #[test]
    fn confirmation_commands_round_trip_over_real_socket() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = unique_sock_path("confirmations");
        let _ = std::fs::remove_file(&path);
        std::env::set_var("JARVIS_SOCKET", &path);

        let listener = UnixListener::bind(&path).unwrap();
        let client = IpcClient::new();

        let (stream, _) = listener.accept().unwrap();
        let mut write_half = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);

        wait_for_event(&client, |e| matches!(e, IpcEvent::Connected));
        assert_eq!(read_line(&mut reader), hello_message());

        client.list_confirmations();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "list_confirmations"})
        );

        client.approve_confirmation("req1".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "approve_confirmation", "id": "req1"})
        );

        client.deny_confirmation("req2".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "deny_confirmation", "id": "req2"})
        );

        client.allow_confirmation_for_chat("req3".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "approve_confirmation", "id": "req3", "for_chat": true})
        );

        // Per-task approve (#187): the daemon denies the unlisted items, so the
        // indices must reach the wire exactly as chosen.
        client.partial_approve_confirmation("req5".into(), vec![0, 2]);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({
                "type": "partial_approve_confirmation",
                "id": "req5",
                "approved_indices": [0, 2],
            })
        );

        client.approve_all_confirmations(vec!["req1".into(), "req2".into()]);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "approve_all_confirmations", "ids": ["req1", "req2"]})
        );

        write_half
            .write_all(
                b"{\"type\":\"confirmation_list\",\"confirmations\":\
                   [{\"id\":\"req1\",\"tool_names\":[\"fs.delete\"],\"created_at\":1.0}]}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::ConfirmationList(_))) {
            IpcEvent::ConfirmationList(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0]["id"], "req1");
            }
            _ => unreachable!(),
        }

        // Covers the PARSE path only. This assertion passes against the
        // pre-fix tree too, because parsing was never broken -- lib.rs
        // discarded the parsed event instead of emitting it. Kept as
        // regression cover for the wire format; the forwarding fix itself is
        // not provable here (it needs a Tauri AppHandle) and was verified by
        // inspection of the emit arm.
        write_half
            .write_all(b"{\"type\":\"error\",\"message\":\"tool exploded\"}\n")
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::Error(_))) {
            IpcEvent::Error(message) => assert!(message.contains("tool exploded")),
            _ => unreachable!(),
        }

        write_half
            .write_all(b"{\"type\":\"ack\",\"message\":\"Approved req1\"}\n")
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::Ack { .. })) {
            IpcEvent::Ack {
                message,
                for_request,
            } => {
                assert_eq!(message, "Approved req1");
                assert_eq!(for_request, None);
            }
            _ => unreachable!(),
        }

        write_half
            .write_all(b"{\"type\":\"confirmation_request\",\"id\":\"req3\",\"tools\":[\"net.request\"]}\n")
            .unwrap();
        match wait_for_event(&client, |e| {
            matches!(e, IpcEvent::ConfirmationRequest { .. })
        }) {
            IpcEvent::ConfirmationRequest { id, tool_names } => {
                assert_eq!(id, "req3");
                assert_eq!(tool_names, vec!["net.request".to_string()]);
            }
            _ => unreachable!(),
        }

        client.set_setting("WAKE_CHIME_PATH".into(), "/tmp/my-chime.wav".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "set_setting", "key": "WAKE_CHIME_PATH", "value": "/tmp/my-chime.wav"})
        );

        write_half
            .write_all(
                b"{\"type\":\"config_updated\",\"key\":\"WAKE_CHIME_PATH\",\"value\":\"/tmp/my-chime.wav\"}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::ConfigUpdated { .. })) {
            IpcEvent::ConfigUpdated { key, value } => {
                assert_eq!(key, "WAKE_CHIME_PATH");
                assert_eq!(value, serde_json::json!("/tmp/my-chime.wav"));
            }
            _ => unreachable!(),
        }

        write_half
            .write_all(
                b"{\"type\":\"config_error\",\"key\":\"WAKE_CHIME_PATH\",\"message\":\"not a file: x\"}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::ConfigError { .. })) {
            IpcEvent::ConfigError { key, message } => {
                assert_eq!(key, "WAKE_CHIME_PATH");
                assert_eq!(message, "not a file: x");
            }
            _ => unreachable!(),
        }

        std::env::remove_var("JARVIS_SOCKET");
        let _ = std::fs::remove_file(&path);
    }

    // Same rationale as confirmation_commands_round_trip_over_real_socket --
    // proves the settings-panel (jarvisos-app#12) wire format byte-for-byte
    // against the actual IpcClient background threads.
    #[test]
    fn settings_and_provider_commands_round_trip_over_real_socket() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = unique_sock_path("settings");
        let _ = std::fs::remove_file(&path);
        std::env::set_var("JARVIS_SOCKET", &path);

        let listener = UnixListener::bind(&path).unwrap();
        let client = IpcClient::new();

        let (stream, _) = listener.accept().unwrap();
        let mut write_half = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);

        wait_for_event(&client, |e| matches!(e, IpcEvent::Connected));
        assert_eq!(read_line(&mut reader), hello_message());

        client.get_settings();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "get_settings"})
        );

        write_half
            .write_all(
                b"{\"type\":\"settings\",\"settings\":[{\"key\":\"RAG_TOP_K\",\"kind\":\"int\",\"value\":5}]}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::Settings(_))) {
            IpcEvent::Settings(list) => {
                assert_eq!(
                    list,
                    vec![serde_json::json!({"key": "RAG_TOP_K", "kind": "int", "value": 5})]
                );
            }
            _ => unreachable!(),
        }

        client.set_setting("CONFIRMATION_MODE".into(), "ask_all".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "set_setting", "key": "CONFIRMATION_MODE", "value": "ask_all"})
        );

        client.set_setting("VOICE_SPEAK_COMMENTS".into(), false.into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "set_setting", "key": "VOICE_SPEAK_COMMENTS", "value": false})
        );

        client.get_health(true);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "get_status", "full": true})
        );

        client.list_work();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "list_work"})
        );

        client.move_provider("my-ollama".into(), 1);
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "move_provider", "name": "my-ollama", "position": 1})
        );

        client.list_providers();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "list_providers"})
        );

        client.add_provider(
            "ollama".into(),
            "qwen3:8b".into(),
            Some("my-ollama".into()),
            None,
            None,
            None,
            true,
        );
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({
                "type": "add_provider",
                "ptype": "ollama",
                "model": "qwen3:8b",
                "name": "my-ollama",
                "url": null,
                "api_key": null,
                "temperature": null,
                "vision": true,
            })
        );

        client.edit_provider(
            "my-ollama".into(),
            serde_json::json!({"model": "qwen3:14b"}),
        );
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({
                "type": "edit_provider",
                "name": "my-ollama",
                "fields": {"model": "qwen3:14b"},
            })
        );

        client.remove_provider("my-ollama".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "remove_provider", "name": "my-ollama"})
        );

        write_half
            .write_all(
                b"{\"type\":\"provider_list\",\"providers\":[{\"name\":\"my-ollama\",\"type\":\"ollama\"}]}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::ProviderList(_))) {
            IpcEvent::ProviderList(list) => {
                assert_eq!(list.len(), 1);
                assert_eq!(list[0]["name"], "my-ollama");
            }
            _ => unreachable!(),
        }

        write_half
            .write_all(b"{\"type\":\"provider_error\",\"message\":\"boom\"}\n")
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::ProviderError(_))) {
            IpcEvent::ProviderError(message) => assert_eq!(message, "boom"),
            _ => unreachable!(),
        }

        std::env::remove_var("JARVIS_SOCKET");
        let _ = std::fs::remove_file(&path);
    }

    // Same rationale as the two tests above -- proves jarvisos-app#17's
    // list_clients/shutdown_request/DAEMON_SHUTDOWN wire format against the
    // real IpcClient background threads, not a reimplementation.
    #[test]
    fn shutdown_protocol_round_trips_over_real_socket() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let path = unique_sock_path("shutdown");
        let _ = std::fs::remove_file(&path);
        std::env::set_var("JARVIS_SOCKET", &path);

        let listener = UnixListener::bind(&path).unwrap();
        let client = IpcClient::new();

        let (stream, _) = listener.accept().unwrap();
        let mut write_half = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);

        wait_for_event(&client, |e| matches!(e, IpcEvent::Connected));
        assert_eq!(read_line(&mut reader), hello_message());

        client.list_clients();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "list_clients"})
        );

        client.list_password_requests();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "list_password_requests"})
        );
        client.answer_password("r1".into(), "hunter2".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "password_response", "id": "r1", "password": "hunter2"})
        );
        client.cancel_password("r2".into());
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "password_cancel", "id": "r2"})
        );

        write_half
            .write_all(b"{\"type\":\"client_list\",\"clients\":[\"jarvis-app\",\"TUI\"]}\n")
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::ClientList(_))) {
            IpcEvent::ClientList(clients) => {
                assert_eq!(clients, vec!["jarvis-app".to_string(), "TUI".to_string()])
            }
            _ => unreachable!(),
        }

        client.request_daemon_shutdown();
        assert_eq!(
            read_line(&mut reader),
            serde_json::json!({"type": "shutdown_request"})
        );

        write_half
            .write_all(
                b"{\"type\":\"DAEMON_SHUTDOWN\",\"state\":\"idle\",\"goals\":[],\
                   \"session_id\":\"sess-1\",\"timestamp\":1700000000.5}\n",
            )
            .unwrap();
        match wait_for_event(&client, |e| matches!(e, IpcEvent::DaemonShutdown { .. })) {
            IpcEvent::DaemonShutdown {
                state,
                goals,
                session_id,
                timestamp,
            } => {
                assert_eq!(state, "idle");
                assert!(goals.is_empty());
                assert_eq!(session_id, Some("sess-1".to_string()));
                assert_eq!(timestamp, 1700000000.5);
            }
            _ => unreachable!(),
        }

        std::env::remove_var("JARVIS_SOCKET");
        let _ = std::fs::remove_file(&path);
    }
}
