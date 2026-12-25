use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{CommandFactory, Parser};
use deskdive::{
    audio, bench,
    cli::{
        Cli, Command, DaemonCommand, DaemonProcess, ExitStatusCode, bare_command, dispatch_config,
        dispatch_credentials, dispatch_management, dispatch_provider, dispatch_record,
        dispatch_session, dispatch_uplink, ipc_error_exit, ipc_output, machine_error,
        print_result_localized,
    },
    config::{AppConfig, CredentialsStore, EnvFileStore, MemoryStore, default_config_dir},
    control::{self, ControlHandle, ControlRuntime, DesktopClaim, ExecutionMode},
    daemon::{
        DaemonIpc, DaemonServer, IpcRequest, IpcResponse, LocalIpcClient, default_ipc_endpoint,
        spawn_ipc_server, watch::Watcher,
    },
    desktop::{self, DesktopBackend},
    host::{HostError, IpcHost},
    i18n::{I18nCatalog, Locale, MsgKey},
    mcp,
    models::{
        BrainPlan, Catalog, DecisionPlan, ModelBundle, ModelError, RoutePlan, SessionMeter,
        routing::RoutingConfig,
    },
    overlay::{self, Overlay},
    recording,
    telemetry::JsonlLedger,
    tui,
};
use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt, util::SubscriberInitExt};

mod doctor;
#[cfg(target_os = "linux")]
mod headless;
mod interactive;

type Error = Box<dyn std::error::Error + Send + Sync>;

fn default_toml_path() -> Result<PathBuf, Error> {
    Ok(default_config_dir()
        .ok_or("Home directory unavailable")?
        .join("deskdive.toml"))
}

#[cfg(any(target_os = "macos", test))]
fn needs_appkit(cli: &Cli) -> bool {
    match &cli.command {
        Some(Command::Mcp {
            print_config,
            headless,
        }) => !print_config && !headless,
        Some(Command::Run { headless, .. }) => !headless,
        Some(Command::Doctor { .. })
        | Some(Command::SelfCheck)
        | Some(Command::Daemon(deskdive::cli::DaemonCommand::Run)) => true,
        Some(Command::Bench { gui, .. }) => *gui,
        _ => false,
    }
}

fn cli_routes(cli: &Cli) -> Result<RoutingConfig, Error> {
    let text_only = matches!(
        cli.command,
        Some(Command::Run {
            text_only: true,
            ..
        })
    );
    let mut config = match &cli.config {
        Some(file) => RoutingConfig::from_file(file)?,
        None if matches!(
            cli.command,
            Some(Command::Run { .. } | Command::Doctor { .. })
        ) =>
        {
            RoutingConfig::interactive(text_only)
        }
        None => RoutingConfig::default(),
    };
    if text_only {
        config.routing.speech = "disabled".into();
    }
    Ok(config)
}

fn cli_app_config(cli: &Cli) -> Result<AppConfig, Error> {
    let text_only = matches!(
        cli.command,
        Some(Command::Run {
            text_only: true,
            ..
        })
    );
    let mut config = if let Some(file) = &cli.config {
        AppConfig::from_toml_str(&std::fs::read_to_string(file)?)?
    } else if let Ok(default_file) = default_toml_path()
        && default_file.exists()
    {
        AppConfig::from_file(&default_file)?
    } else {
        deskdive::config::legacy::normalize_v03(&cli_routes(cli)?)?
    };
    if text_only || matches!(cli.command, Some(Command::Bench { .. })) {
        config.routing.speech = deskdive::config::RoleRoute::Named("disabled".into());
    }
    Ok(config)
}

fn management_app_config(cli: &Cli) -> Result<(PathBuf, AppConfig), Error> {
    if let Some(file) = &cli.config {
        let abs = std::path::absolute(file)?;
        return Ok((abs.clone(), AppConfig::from_file(&abs)?));
    }
    let path = default_toml_path()?;
    let app = if path.exists() {
        AppConfig::from_file(&path)?
    } else {
        AppConfig::default()
    };
    Ok((path, app))
}

fn run_dir() -> io::Result<PathBuf> {
    Ok(default_config_dir()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "run directory"))?
        .join("run"))
}

fn sanitized_id(value: &str) -> String {
    let mut out: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.:".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || !out.as_bytes()[0].is_ascii_alphanumeric() {
        out.insert(0, 'x');
    }
    out.truncate(96);
    out
}

fn desktop_claim(app: &AppConfig) -> Result<Option<DesktopClaim>, Error> {
    if app.control.execution_mode >= ExecutionMode::DryRun {
        return Ok(None);
    }
    let dir = run_dir()?;
    fs_ensure_private_dir(&dir)?;
    Ok(Some(DesktopClaim::try_acquire(&dir)?))
}

/// A tool server has no speech or Brain turns. The resident host can also
/// supervise local work while an optional cloud route is unconfigured.
fn configure_host_roles(
    app: &mut AppConfig,
    store: &EnvFileStore,
    mcp: bool,
) -> Result<(), ModelError> {
    if mcp {
        app.routing.speech = "disabled".into();
        app.routing.brain = "disabled".into();
    }
    let mut routing = app.routing.clone();
    for (role, route, fallback) in [
        ("brain", &mut routing.brain, "disabled"),
        ("speech", &mut routing.speech, "disabled"),
        ("decide", &mut routing.decide, "local"),
        ("motor", &mut routing.motor, "direct"),
        ("verify", &mut routing.verify, "os"),
    ] {
        let Some(provider) = app.active_provider(role, route)? else {
            continue;
        };
        match store.resolve(&provider) {
            Ok(_) => continue,
            Err(ModelError::MissingEnv { .. }) => {
                tracing::warn!(
                    role,
                    fallback,
                    "Missing credential, using built-in route for this session"
                );
                *route = fallback.into();
                if role == "decide" {
                    // Losing a configured remote risk check cannot relax admission.
                    app.control.execution_mode =
                        app.control.execution_mode.max(ExecutionMode::StepConfirm);
                }
            }
            Err(error) => return Err(error),
        }
    }
    app.routing = routing;
    if app.routing.brain.provider() == "disabled" && app.routing.speech.provider() == "passthrough"
    {
        app.routing.speech = "disabled".into();
    }
    Ok(())
}

fn bind_runtime(
    app: &AppConfig,
    store: &EnvFileStore,
    ledger: Arc<JsonlLedger>,
) -> Result<(ModelBundle, ControlRuntime, DecisionPlan), ModelError> {
    let plan = RoutePlan::resolve(app, &Catalog::builtin())?;
    let meter = SessionMeter::new(app.control.max_session_micro_usd);
    meter.set_usage_sink(deskdive::telemetry::usage::auxiliary_usage_sink(
        ledger.clone(),
    ));
    let mut models = plan.bind(app, store, Some(meter.clone()))?;
    models.speech =
        deskdive::models::speech::with_eot(models.speech, app.control.speech_eot.as_ref())?;
    let (provider, model, tariff) = match &plan.brain {
        BrainPlan::Remote(route) => (
            route.engine.as_str(),
            route.model.as_deref().unwrap_or("unknown"),
            route.tariff,
        ),
        BrainPlan::Disabled => ("disabled", "unknown", None),
    };
    let runtime = ControlRuntime {
        pricing: Some(Arc::new(move |usage| {
            tariff.map(|rate| rate.quote_micro_usd(&usage))
        })),
        session_meter: Some(meter),
        telemetry: Some((ledger, sanitized_id(provider), sanitized_id(model))),
        ..Default::default()
    };
    Ok((models, runtime, plan.decide))
}

struct DesktopRuntime {
    desktop: Arc<dyn DesktopBackend>,
    models: ModelBundle,
    server: Option<DaemonServer>,
}

/// Acquire exclusive input ownership before constructing any acting Owner.
/// Passive and attached benchmarks need only the capture and inference adapters.
async fn launch(
    command: &Command,
    mut app: AppConfig,
    hud: overlay::HudOptions,
    config_path: PathBuf,
    attached: bool,
) -> Result<DesktopRuntime, Error> {
    let resident = matches!(command, Command::Daemon(DaemonCommand::Run));
    let local = !attached && !matches!(command, Command::Bench { gui: false, .. });
    let claim = if local { desktop_claim(&app)? } else { None };
    let root = default_config_dir().ok_or("Home directory unavailable")?;
    let store = EnvFileStore::new(root.join("env"));
    let mcp = matches!(command, Command::Mcp { .. });
    if resident || mcp {
        configure_host_roles(&mut app, &store, mcp)?;
    }
    #[cfg(target_os = "linux")]
    if let Some(gap_ms) = app.control.x11_repeat_key_gap_ms {
        deskdive::desktop::X11Desktop::set_repeat_key_gap_ms(gap_ms);
    }
    #[cfg(target_os = "linux")]
    let desktop = if resident {
        desktop::platform_desktop_with_settings(&app.control)?
    } else {
        linux_desktop(command, &app.control)?
    };
    #[cfg(not(target_os = "linux"))]
    let desktop = desktop::platform_desktop()?;
    if !local {
        let models = deskdive::models::routing::build_models_for_app(&app, &store)?;
        return Ok(DesktopRuntime {
            desktop,
            models,
            server: None,
        });
    }
    let ledger = Arc::new(JsonlLedger::new(root.join("telemetry"))?);
    let (mut models, runtime, decision) = bind_runtime(&app, &store, ledger.clone())?;
    if matches!(command, Command::Run { dev: true, .. }) {
        models.brain = deskdive::models::brain::with_standalone_trace(models.brain);
    }
    let headless = match command {
        Command::Mcp { headless, .. } => *headless || !desktop.capabilities().capture,
        Command::Run { headless, .. } => *headless,
        _ => false,
    };
    let overlay: Arc<dyn Overlay> = if headless {
        Arc::new(overlay::NoopOverlay::new())
    } else {
        overlay::platform_overlay_with_options(hud.clone())?
    };
    let (audio, recording) = if resident || matches!(command, Command::Run { .. }) {
        let audio_tap = audio::AudioTap::new();
        let audio = if !matches!(
            command,
            Command::Run {
                text_only: true,
                ..
            }
        ) && (models.capabilities.speech_input
            || models.capabilities.brain_audio_output)
        {
            match audio::platform_audio_with_tap(Some(audio_tap.clone())) {
                Ok(audio) => Some(audio),
                Err(e) if resident => {
                    tracing::warn!("Daemon audio unavailable: {e}");
                    None
                }
                Err(e) => return Err(e.into()),
            }
        } else {
            None
        };
        let recording = recording::RecordingController::new(
            app.recording.clone(),
            app.control.monitor_id.clone(),
            Some(audio_tap),
        );
        (audio, Some(recording))
    } else {
        (None, None)
    };
    let watcher = (resident && app.watch.enabled).then(|| {
        Watcher::new(
            &app,
            decision,
            runtime.session_meter.clone().expect("bound session meter"),
            models.decider.clone(),
            desktop.clone(),
            overlay.clone(),
        )
    });
    let control = ControlHandle::start_with_runtime(
        control::ControlConfig::from(&app),
        desktop.clone(),
        overlay.clone(),
        audio.clone(),
        models.clone(),
        runtime,
    )
    .await?;
    // Standalone sessions use the same panel dispatcher and guarded mode
    // changes as the daemon, without binding IPC or hosting external agents.
    if !resident {
        app.uplinks.clear();
    }
    let mut server = DaemonServer::new_with_options(
        control,
        overlay,
        config_path,
        &app,
        ledger,
        Some(&hud),
        (!headless).then(deskdive::tray::platform_tray),
        claim,
        resident.then(|| desktop.clone()),
    )?;
    if let Some(recording) = recording {
        server = server.with_recording(recording);
    }
    if let Some(watcher) = watcher {
        server = server.with_watcher(watcher);
    }
    if let Some(audio) = audio {
        server = server.with_voice_device(audio);
    }
    Ok(DesktopRuntime {
        desktop,
        models,
        server: Some(server),
    })
}

fn read_daemon_logs() -> io::Result<Vec<String>> {
    let log_path = run_dir()?.join("daemon.log");
    let file = match std::fs::File::open(log_path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut lines = VecDeque::with_capacity(200);
    for line in io::BufReader::new(file).lines() {
        let line = line?;
        if lines.len() == 200 {
            lines.pop_front();
        }
        lines.push_back(line);
    }
    Ok(lines.into_iter().collect())
}

// Forward only CLI overrides. The process that owns the HUD reads its own
// config and detects its own locale when the user omitted an option.
fn hud_override_args(cli: &Cli) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(locale) = cli.locale {
        args.extend(["--locale".into(), locale.tag().into()]);
    }
    for (flag, value) in [
        ("--hud-anchor", serde_json::to_value(cli.hud_anchor)),
        ("--hud-style", serde_json::to_value(cli.hud_style)),
    ] {
        if let Ok(serde_json::Value::String(value)) = value {
            args.extend([flag.into(), value]);
        }
    }
    if let Some(skin) = &cli.skin {
        // Skin IDs can start with a dash. Keep the value attached to its flag.
        args.push(format!("--skin={}", skin.as_str()));
    }
    if cli.hud_top_offset != overlay::DEFAULT_TOP_OFFSET {
        args.extend(["--hud-top-offset".into(), cli.hud_top_offset.to_string()]);
    }
    if let Some(scale) = cli.hud_scale {
        args.extend(["--hud-scale".into(), scale.to_string()]);
    }
    args
}

struct LocalDaemonProcess {
    config: Option<PathBuf>,
    hud_args: Vec<String>,
    #[cfg(target_os = "linux")]
    session: Option<deskdive::session::Session>,
    hud: overlay::HudOptions,
    app: AppConfig,
    config_path: PathBuf,
}

impl LocalDaemonProcess {
    fn from_cli(cli: &Cli, app: AppConfig, config_path: PathBuf) -> Self {
        Self {
            config: cli.config.clone(),
            hud_args: hud_override_args(cli),
            #[cfg(target_os = "linux")]
            session: cli.session,
            hud: cli.hud_options(&app),
            app,
            config_path,
        }
    }

    async fn run_until_signal(&self) -> Result<Option<ExitStatusCode>, Error> {
        let session = launch(
            &Command::Daemon(DaemonCommand::Run),
            self.app.clone(),
            self.hud.clone(),
            self.config_path.clone(),
            false,
        )
        .await?;
        let server = session.server.expect("daemon owns its local session");
        let mut task = spawn_ipc_server(default_ipc_endpoint(), server.clone())?;
        let shutdown = async {
            #[cfg(unix)]
            {
                let mut sigterm =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                tokio::select! {
                    r = tokio::signal::ctrl_c() => r.map(|()| ExitStatusCode::SigInt),
                    _ = sigterm.recv() => Ok(ExitStatusCode::SigTerm),
                }
            }
            #[cfg(not(unix))]
            {
                tokio::signal::ctrl_c()
                    .await
                    .map(|()| ExitStatusCode::SigInt)
            }
        };
        tokio::select! {
            res = &mut task => {
                res.map_err(io::Error::other)??;
                Ok(None)
            }
            sig = shutdown => {
                server.cancellation_token().cancel();
                task.await.map_err(io::Error::other)??;
                Ok(Some(sig?))
            }
        }
    }
}

impl DaemonProcess for LocalDaemonProcess {
    fn run(&self) -> futures::future::BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            self.run_until_signal().await.map_err(io::Error::other)?;
            Ok(())
        })
    }

    fn start(&self) -> io::Result<u32> {
        let exe = std::env::current_exe()?;
        let dir = run_dir()?;
        fs_ensure_private_dir(&dir)?;
        let log_path = dir.join("daemon.log");
        let log_out = open_private_log(&log_path)?;
        let log_err = log_out.try_clone()?;
        let mut cmd = std::process::Command::new(exe);
        if let Some(cfg) = &self.config {
            cmd.args(["--config"]).arg(cfg);
        }
        cmd.args(&self.hud_args);
        #[cfg(target_os = "linux")]
        if let Some(session) = self.session {
            cmd.args(["--session", session.id()]);
        }
        cmd.args(["daemon", "run"])
            .stdin(std::process::Stdio::null())
            .stdout(log_out)
            .stderr(log_err);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::Foundation::{
                HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
            };

            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetStdHandle(n_std_handle: u32) -> *mut core::ffi::c_void;
            }

            // Inheriting the launcher's pipe writers keeps the UI waiting for EOF.
            for stream in [-10i32, -11, -12] {
                let handle = unsafe { GetStdHandle(stream as u32) };
                if !handle.is_null()
                    && handle != INVALID_HANDLE_VALUE
                    && unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            cmd.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        }
        let mut child = cmd.spawn()?;
        let pid = child.id();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let probe = std::thread::spawn(move || -> io::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let client = LocalIpcClient::connect_default();
            while std::time::Instant::now() < deadline {
                if let Some(status) = child.try_wait()? {
                    return Err(io::Error::other(format!("daemon exited early ({status})")));
                }
                if let Ok(IpcResponse::Status(status)) =
                    rt.block_on(client.request(IpcRequest::Status))
                    && status.instance.as_ref().is_some_and(|meta| {
                        meta.pid == pid
                            && meta.protocol_version == deskdive::host::IPC_PROTOCOL_VERSION
                    })
                {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            child.kill()?;
            child.wait()?;
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "daemon did not become ready",
            ))
        });
        probe
            .join()
            .map_err(|_| io::Error::other("probe panicked"))??;
        Ok(pid)
    }

    fn logs(&self) -> io::Result<Vec<String>> {
        read_daemon_logs()
    }
}

fn fs_ensure_private_dir(dir: &std::path::Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn open_private_log(path: &std::path::Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Whether a question may be put to the user. `deskdive mcp` never asks, even
/// on a terminal: stdin carries the protocol, so a prompt would corrupt it.
#[cfg(target_os = "linux")]
fn may_ask(command: &Command, stdin_is_terminal: bool, stderr_is_terminal: bool) -> bool {
    !matches!(command, Command::Mcp { .. }) && stdin_is_terminal && stderr_is_terminal
}

/// What to do about the session decision. Free of I/O so the policy can be tested.
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// Connect to the desktop the decision describes.
    Connect,
    /// Carry on without a display: conversation and tool discovery only.
    NoDisplay(String),
    /// Ask the user which display server this is.
    Ask(String),
    /// Nobody can be asked, so use what the session itself declares.
    Assume(deskdive::session::Session, String),
    Fail(String),
}

#[cfg(target_os = "linux")]
const HOW_TO_CHOOSE: &str =
    "Choose with --session wayland or --session x11, or set DESKDIVE_SESSION.";

/// `optional_display`: the command is useful without a desktop (`mcp`,
/// `run --headless`). `explicit`: the user named the session with `--session`
/// or `DESKDIVE_SESSION`, so a problem with it is theirs to hear about rather
/// than something to work around. `may_ask`: a question can safely be put.
#[cfg(target_os = "linux")]
fn plan(
    outcome: &deskdive::session::Outcome,
    optional_display: bool,
    explicit: bool,
    may_ask: bool,
) -> Plan {
    use deskdive::session::Outcome;
    match outcome {
        Outcome::Ready { .. } => Plan::Connect,
        Outcome::Headless if optional_display => {
            Plan::NoDisplay("No display found. Desktop actions are unavailable.".into())
        }
        Outcome::Headless => Plan::Fail(
            "No display found. Run inside a graphical session, or use \
             `deskdive run --headless --text-only` for conversation only."
                .into(),
        ),
        // Variables point at a display server that is not there. As without any
        // display, these commands still offer conversation and tool discovery.
        Outcome::Unreachable { reason } if optional_display => {
            Plan::NoDisplay(format!("{reason}. Desktop actions are unavailable."))
        }
        Outcome::Unreachable { reason } => Plan::Fail(reason.clone()),
        // A build that cannot drive the detected desktop is no worse off than
        // having no display. But if the user asked for exactly this, say so.
        Outcome::Unsupported { reason, .. } if optional_display && !explicit => {
            Plan::NoDisplay(format!("{reason}. Desktop actions are unavailable."))
        }
        Outcome::Unsupported { reason, .. } => Plan::Fail(reason.clone()),
        // The user's own input was wrong, for example a mistyped
        // DESKDIVE_SESSION. Asking would paper over it.
        Outcome::NeedsChoice {
            reason,
            fallback: None,
        } => Plan::Fail(format!("{reason}. {HOW_TO_CHOOSE}")),
        Outcome::NeedsChoice { reason, .. } if may_ask => Plan::Ask(reason.clone()),
        // Where the signals merely disagree, do what DeskDive did before it
        // could tell, rather than refuse to start.
        Outcome::NeedsChoice {
            reason,
            fallback: Some(session),
        } => Plan::Assume(*session, reason.clone()),
    }
}

/// Whether native Wayland is what the decision needs, so that failing to start
/// it is the new code's doing and not the user's X11 setup.
#[cfg(target_os = "linux")]
fn needs_wayland(outcome: &deskdive::session::Outcome) -> bool {
    use deskdive::session::{Outcome, Session};
    match outcome {
        Outcome::Ready { control, .. } => control.backend == Session::Wayland,
        Outcome::Unsupported { session, .. } => *session == Session::Wayland,
        _ => false,
    }
}

/// Picks the display backend with as little user effort as possible: detect it,
/// else use the remembered answer, else ask, else explain how to choose.
///
/// Only the policy lives here: when a missing display is acceptable and when
/// asking is safe. The decision itself comes from `session::resolve`, which
/// `platform_desktop`, `doctor` and the overlay share, so it is made once.
#[cfg(target_os = "linux")]
fn linux_desktop(
    command: &Command,
    settings: &deskdive::config::ControlSettings,
) -> Result<Arc<dyn DesktopBackend>, Error> {
    use deskdive::session::{self, Outcome};
    use std::io::IsTerminal;

    // These can run without a display, for conversation and tool discovery.
    let optional_display = matches!(
        command,
        Command::Mcp { .. } | Command::Run { headless: true, .. }
    );
    let may_ask = may_ask(
        command,
        io::stdin().is_terminal(),
        io::stderr().is_terminal(),
    );

    let outcome = session::resolve();
    let named = matches!(
        &outcome,
        Outcome::Ready {
            how: session::How::Requested(_),
            ..
        } | Outcome::Unsupported {
            how: session::How::Requested(_),
            ..
        }
    );
    // A question or an assumption settles the session, and the decision is made
    // again with it. A session settled this way was not named by the user up
    // front, so it is not held to the strictness of `--session`.
    let (outcome, explicit, step) = match plan(&outcome, optional_display, named, may_ask) {
        Plan::Ask(reason) => {
            let answer = session::ask(&reason, &mut io::stdin().lock(), &mut io::stderr())?
                .ok_or(HOW_TO_CHOOSE)?;
            session::set_requested(answer.session);
            if answer.remember {
                let path = session::remember(answer.session)?;
                eprintln!(
                    "Saved to {}. To be asked again, run with --forget-session, \
                     for example `deskdive run --forget-session`.",
                    path.display()
                );
            }
            let outcome = session::resolve();
            let step = plan(&outcome, optional_display, false, false);
            (outcome, false, step)
        }
        Plan::Assume(session, reason) => {
            tracing::warn!("{reason}. Using {session}. {HOW_TO_CHOOSE}");
            session::set_requested(session);
            let outcome = session::resolve();
            let step = plan(&outcome, optional_display, false, false);
            (outcome, false, step)
        }
        step => (outcome, named, step),
    };
    match step {
        Plan::NoDisplay(why) => {
            tracing::warn!("{why}");
            return Ok(Arc::new(headless::NoDisplay));
        }
        Plan::Fail(reason) => return Err(reason.into()),
        Plan::Connect => {}
        Plan::Ask(_) | Plan::Assume(..) => unreachable!("a settled session needs no question"),
    }
    if let Outcome::Ready { session, how, .. } = &outcome {
        tracing::info!("{session} session ({how})");
    }
    match desktop::platform_desktop_with_settings(settings) {
        // The same courtesy once the backend was actually tried: no capture helper, a
        // compositor that went away, or a build without Wayland.
        Err(e) if optional_display && !explicit && needs_wayland(&outcome) => {
            tracing::warn!("{e}. Desktop actions are unavailable.");
            Ok(Arc::new(headless::NoDisplay))
        }
        other => Ok(other?),
    }
}

#[derive(Debug)]
struct ExitCodeError {
    code: ExitStatusCode,
    announce: bool,
}

impl std::fmt::Display for ExitCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&deskdive::cli::machine_error(self.code))
    }
}

impl std::error::Error for ExitCodeError {}

// IPC and onboarding commands must keep working without a readable configuration.
fn output_locale(cli: &Cli) -> Locale {
    if cli.json {
        return Locale::En;
    }
    cli.locale.unwrap_or_else(|| {
        management_app_config(cli)
            .map(|(_, app)| cli.hud_options(&app).locale)
            .unwrap_or_else(|_| Locale::detect_system())
    })
}

fn record_error(cli: &Cli, code: &str, message: &str) -> Result<(), Error> {
    if cli.json {
        let value = serde_json::json!({"ok":false, "error":code, "detail":message});
        print_result_localized(&value, true, Locale::En)?;
    } else {
        let key = match code {
            "no_ffmpeg" => MsgKey::RecNoFfmpeg,
            "clean_unsupported" => MsgKey::RecCleanUnsupported,
            "disk_full" => MsgKey::RecDiskFull,
            "not_active" => MsgKey::RecOff,
            "already_active" => MsgKey::CliBlocked,
            "permission_denied" => MsgKey::TuiPermissionDenied,
            "unavailable" => MsgKey::RecUnavailable,
            _ => MsgKey::RecNoticeFailed,
        };
        eprintln!(
            "{} ({code})",
            I18nCatalog::new(output_locale(cli)).text(key)
        );
    }
    Err(Box::new(ExitCodeError {
        code: ipc_error_exit(code),
        announce: false,
    }))
}

async fn execute(mut cli: Cli) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    let requested_session = cli.session.map(|s| match s {
        deskdive::session::Session::X11 => "x11".to_owned(),
        deskdive::session::Session::Wayland => "wayland".to_owned(),
    });
    #[cfg(not(target_os = "linux"))]
    let requested_session: Option<String> = None;
    #[cfg(target_os = "linux")]
    {
        if cli.forget_session {
            match deskdive::session::forget()? {
                true => eprintln!("Forgot the saved display server choice."),
                false => eprintln!("No saved display server choice to forget."),
            }
        }
        if let Some(session) = cli.session {
            deskdive::session::set_requested(session);
        }
    }
    #[cfg(all(target_os = "linux", feature = "wayland"))]
    if let Some(Command::Register { overwrite }) = &cli.command {
        let path = deskdive::desktop::kwin::register_current(*overwrite)?;
        print_result_localized(
            &serde_json::json!({"registered":path}),
            cli.json,
            output_locale(&cli),
        )?;
        return Ok(());
    }
    // These commands must work before onboarding and never start a desktop.
    match cli.command.take() {
        Some(Command::Credential(action)) => {
            let store = EnvFileStore::new(
                default_config_dir()
                    .ok_or("Home directory unavailable")?
                    .join("env"),
            );
            print_result_localized(
                &dispatch_credentials(&store, action)?,
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        Some(Command::Config(action)) => {
            let hud_locale = output_locale(&cli);
            let path = cli.config.map_or_else(default_toml_path, Ok)?;
            let value = dispatch_config(&path, action)?;
            if !cli.json
                && let Some(diff) = value["diff"].as_str()
            {
                print!("{diff}");
            } else {
                print_result_localized(&value, cli.json, hud_locale)?;
            }
            return Ok(());
        }
        Some(Command::Provider(action)) => {
            let hud_locale = output_locale(&cli);
            let path = cli.config.map_or_else(default_toml_path, Ok)?;
            print_result_localized(
                &dispatch_provider(&path, action).await?,
                cli.json,
                hud_locale,
            )?;
            return Ok(());
        }
        command => cli.command = command,
    }
    if let Some(Command::Doctor { auth, all_routes }) = cli.command {
        let app = cli_app_config(&cli)?;
        let hud = cli.hud_options(&app);
        return doctor::run(&app, all_routes, auth, cli.json, hud).await;
    }
    if matches!(cli.command, Some(Command::Ui)) {
        let (config_path, app) = management_app_config(&cli)?;
        let config_root = default_config_dir().ok_or("Home directory unavailable")?;
        let ledger = JsonlLedger::new(config_root.join("telemetry"))?;
        let ipc = LocalIpcClient::connect_default();
        let hud = cli.hud_options(&app);
        return tui::run_with_session(&config_path, hud, requested_session, &ipc, &ledger).await;
    }
    match cli.command {
        Some(Command::Daemon(DaemonCommand::Logs)) => {
            let logs = read_daemon_logs().map_err(|_| ExitCodeError {
                code: ExitStatusCode::Runtime,
                announce: true,
            })?;
            print_result_localized(
                &serde_json::json!({"logs": logs}),
                cli.json,
                output_locale(&cli),
            )?;
            return Ok(());
        }
        Some(
            Command::Daemon(DaemonCommand::Status | DaemonCommand::Stop)
            | Command::Session(_)
            | Command::Uplink { .. }
            | Command::Record { .. },
        ) => {
            let ipc = LocalIpcClient::connect_default();
            let result = match cli.command.take() {
                Some(Command::Daemon(DaemonCommand::Status)) => {
                    ipc.request(IpcRequest::StatusCurrent).await
                }
                Some(Command::Daemon(DaemonCommand::Stop)) => {
                    ipc.request(IpcRequest::Shutdown).await
                }
                Some(Command::Session(action)) => dispatch_session(&ipc, action).await,
                Some(Command::Record { action }) => match dispatch_record(&ipc, action).await {
                    Ok(IpcResponse::Error { code, message }) => {
                        return record_error(&cli, &code, &message);
                    }
                    reply => reply,
                },
                Some(Command::Uplink { action }) => {
                    dispatch_uplink(&ipc, action.unwrap_or_default()).await
                }
                _ => unreachable!(),
            };
            let value = ipc_output(result).map_err(|code| ExitCodeError {
                code,
                announce: true,
            })?;
            print_result_localized(&value, cli.json, output_locale(&cli))?;
            return Ok(());
        }
        _ => {}
    }
    if matches!(
        cli.command,
        Some(
            Command::Daemon(_)
                | Command::Memory { .. }
                | Command::Connect { .. }
                | Command::Disconnect { .. }
                | Command::Usage { .. }
                | Command::History { .. }
                | Command::SelfCheck
        )
    ) {
        let (config_path, app) = management_app_config(&cli)?;
        let config_root = default_config_dir().ok_or("Home directory unavailable")?;
        let ledger = JsonlLedger::new(config_root.join("telemetry"))?;
        let memory_store = MemoryStore::new(&config_root, &app.memory.profile)?;
        let ipc = LocalIpcClient::connect_default();
        let process = LocalDaemonProcess::from_cli(&cli, app.clone(), config_path);
        let hud_locale = process.hud.locale;
        if matches!(cli.command, Some(Command::Daemon(DaemonCommand::Run))) {
            match process.run_until_signal().await {
                Ok(Some(code)) => {
                    return Err(Box::new(ExitCodeError {
                        code,
                        announce: false,
                    }));
                }
                Ok(None) => {
                    print_result_localized(
                        &serde_json::json!({"state":"stopped"}),
                        cli.json,
                        hud_locale,
                    )?;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
        match dispatch_management(&mut cli, &app, &ipc, &process, &ledger, &memory_store).await {
            Ok(Some(value)) => {
                print_result_localized(&value, cli.json, hud_locale)?;
                return Ok(());
            }
            Ok(None) => {}
            Err(err) => {
                let announce = err.json.is_none();
                if let Some(json) = err.json {
                    print_result_localized(&json, true, hud_locale)?;
                    eprintln!("{}", machine_error(err.code));
                } else if !cli.json
                    && let Some(detail) = err.detail
                {
                    eprintln!("{detail}");
                }
                return Err(Box::new(ExitCodeError {
                    code: err.code,
                    announce,
                }));
            }
        }
    }
    let app = cli_app_config(&cli)?;
    let command = cli.command.take().ok_or("Missing command")?;
    let observe_only = matches!(command, Command::Bench { gui: false, .. });
    let attached = if observe_only {
        None
    } else {
        IpcHost::attach(Arc::new(LocalIpcClient::connect_default())).await?
    };
    if let Some(host) = &attached
        && !matches!(command, Command::Bench { .. })
    {
        if matches!(command, Command::Run { dev: true, .. }) {
            return Err("--dev requires a standalone session. A daemon is already running.".into());
        }
        let work = async {
            match command {
                Command::Mcp { .. } => {
                    tracing::info!("MCP ready over resident daemon IPC");
                    Ok(mcp::serve_stdio_over_ipc(host).await?)
                }
                Command::Run { prompt, .. } => interactive::attached(host, prompt).await,
                _ => unreachable!(),
            }
        };
        return tokio::select! {
            result = work => result,
            signal = tokio::signal::ctrl_c() => {
                signal?;
                Err(interrupted())
            }
        };
    }
    let config_path = match &cli.config {
        Some(path) => std::path::absolute(path)?,
        None => default_toml_path()?,
    };
    let capture = control::ControlConfig::from(&app).capture;
    if matches!(command, Command::Run { .. }) && app.routing.brain.provider() == "disabled" {
        eprintln!(
            "No brain selected. Set DEEPSEEK_API_KEY or GEMINI_API_KEY, or choose a profile with --config."
        );
    }
    let hud = cli.hud_options(&app);
    let hud_locale = hud.locale;
    let DesktopRuntime {
        server,
        models,
        desktop,
    } = launch(&command, app, hud, config_path, attached.is_some()).await?;
    let panel = server.as_ref().map(DaemonServer::run_background);
    let host = server.as_ref().map(DaemonServer::host);
    let work = async {
        match command {
            Command::Run {
                prompt, keep_alive, ..
            } => {
                interactive::run(host.unwrap().control(), prompt, hud_locale, keep_alive).await?;
            }
            Command::Bench { output, .. } => {
                let session = match (host, &attached) {
                    (Some(host), _) => bench::BenchSession::Local(host),
                    (_, Some(remote)) => bench::BenchSession::Attached(remote, capture),
                    _ => bench::BenchSession::Observe(capture),
                };
                bench::run_benchmarks(&output, &*desktop, &models, Some(session)).await?;
                if cli.json {
                    let mut report = std::fs::File::open(output.join(bench::SUMMARY_JSON))?;
                    let mut stdout = io::stdout().lock();
                    io::copy(&mut report, &mut stdout)?;
                    writeln!(stdout)?;
                } else {
                    print_result_localized(&serde_json::json!({"path":output}), false, hud_locale)?;
                }
            }
            Command::Mcp { .. } => {
                tracing::info!("MCP ready on standard I/O");
                mcp::serve_stdio(host.unwrap()).await?;
            }
            _ => unreachable!(),
        }
        Ok::<_, Error>(())
    };
    let cancel = server
        .as_ref()
        .map(DaemonServer::cancellation_token)
        .unwrap_or_default();
    let result = tokio::select! {
        result = work => result,
        signal = tokio::signal::ctrl_c() => {
            signal?;
            Err(interrupted())
        },
        _ = cancel.cancelled() => Ok(()),
    };
    if let Some(panel) = panel {
        cancel.cancel();
        panel.await?;
    }
    result
}

fn interrupted() -> Error {
    Box::new(ExitCodeError {
        code: ExitStatusCode::SigInt,
        announce: true,
    })
}

fn start(cli: Cli) -> Result<(), Error> {
    let runtime = tokio::runtime::Runtime::new()?;
    let owns_shutdown = matches!(
        cli.command,
        Some(
            Command::Daemon(DaemonCommand::Run)
                | Command::Run { .. }
                | Command::Mcp { .. }
                | Command::Bench { .. }
        )
    );
    let result = runtime.block_on(async move {
        tokio::select! {
            result = execute(cli) => result,
            signal = tokio::signal::ctrl_c(), if !owns_shutdown => {
                signal?;
                Err(interrupted())
            }
        }
    });
    // Tokio stdin may still have a blocking read in progress after SIGINT.
    runtime.shutdown_background();
    result
}

fn dispatch(mut cli: Cli) -> Result<(), Error> {
    if cli.command.is_none() {
        cli.command = Some(bare_command().map_err(|code| -> Error {
            Box::new(ExitCodeError {
                code,
                announce: false,
            })
        })?);
    }
    // Printing a config must not start AppKit, initialize a desktop, or read credentials.
    if let Some(Command::Mcp {
        print_config: true,
        headless,
    }) = cli.command
    {
        #[cfg(target_os = "linux")]
        if cli.forget_session {
            // Printing changes nothing, so forgetting would silently not happen.
            return Err(
                "--forget-session cannot be combined with `mcp --print-config`, \
                 which only prints. Run `deskdive run --forget-session` on its own first."
                    .into(),
            );
        }
        let mut command = vec![
            std::env::current_exe()?.canonicalize()?,
            PathBuf::from("mcp"),
        ];
        if headless {
            command.push(PathBuf::from("--headless"));
        }
        // The MCP client starts the server later, with its own environment. A
        // session chosen here must travel with the command, or a mixed desktop
        // would quietly fall back to XWayland. An explicit flag wins over the
        // environment, matching session detection precedence.
        #[cfg(target_os = "linux")]
        if let Some(session) = cli
            .session
            .or_else(|| std::env::var("DESKDIVE_SESSION").ok()?.parse().ok())
        {
            command.extend([PathBuf::from("--session"), PathBuf::from(session.id())]);
        }
        if let Some(file) = &cli.config {
            command.extend([PathBuf::from("--config"), std::path::absolute(file)?]);
        }
        command.extend(hud_override_args(&cli).into_iter().map(PathBuf::from));
        let config = serde_json::json!({"mcp":{"servers":{"deskdive":{
            "type":"local", "command":serde_json::to_value(command)?
        }}}});
        let mut stdout = io::stdout().lock();
        serde_json::to_writer_pretty(&mut stdout, &config)?;
        writeln!(stdout)?;
        return Ok(());
    }
    // Keep both the JSON-RPC channel and third-party protocol payloads out of logs.
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")))
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .without_time()
                .with_filter(tracing_subscriber::filter::filter_fn(|meta| {
                    meta.target().starts_with("deskdive")
                })),
        )
        .init();
    #[cfg(target_os = "macos")]
    if needs_appkit(&cli) {
        return deskdive::overlay::run_with_appkit(move || start(cli))?;
    }
    start(cli)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    // clap propagates a global --json before the subcommand after checking conflicts.
    if json && matches!(cli.command, Some(Command::Run { dev: true, .. })) {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--dev cannot be used with --json",
            )
            .exit();
    }
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let status = e.downcast_ref::<ExitCodeError>();
            let code = if let Some(status) = status {
                status.code
            } else {
                match e.downcast_ref::<ModelError>() {
                    Some(ModelError::Config(_) | ModelError::MissingEnv { .. }) => {
                        ExitStatusCode::Config
                    }
                    Some(ModelError::Unavailable(_)) => ExitStatusCode::Unavailable,
                    _ if matches!(
                        e.downcast_ref::<control::ClaimError>(),
                        Some(control::ClaimError::Busy(_))
                    ) || matches!(
                        e.downcast_ref::<HostError>(),
                        Some(HostError::Blocked(_) | HostError::Busy(_))
                    ) =>
                    {
                        ExitStatusCode::Blocked
                    }
                    _ if e.is::<HostError>() => ExitStatusCode::Unavailable,
                    _ => ExitStatusCode::Runtime,
                }
            };
            if status.is_none_or(|s| s.announce) {
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"ok":false,"error":code.name(),"detail":e.to_string()})
                    );
                }
                eprintln!("DeskDive: {e}");
            }
            code.into()
        }
    }
}

#[test]
fn appkit_only_starts_for_commands_that_use_the_hud() {
    let check = |args: &[&str]| needs_appkit(&Cli::try_parse_from(args).unwrap());
    assert!(check(&["deskdive", "mcp"]));
    assert!(!check(&["deskdive", "mcp", "--headless"]));
    assert!(!check(&["deskdive", "mcp", "--print-config"]));
    assert!(!check(&["deskdive", "run", "--headless"]));
    assert!(check(&["deskdive", "doctor"]));
    assert!(check(&["deskdive", "self-check"]));
    assert!(check(&["deskdive", "daemon", "run"]));
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use deskdive::session::{Control, How, Outcome, Session};

    use super::*;

    #[test]
    fn mcp_never_asks_even_on_a_terminal_but_interactive_commands_do() {
        let mcp = Command::Mcp {
            print_config: false,
            headless: false,
        };
        let run = Command::Run {
            prompt: None,
            text_only: false,
            dev: false,
            headless: false,
            keep_alive: false,
        };
        let bench = Command::Bench {
            output: PathBuf::new(),
            gui: false,
        };
        for (stdin, stderr) in [(true, true), (true, false), (false, true), (false, false)] {
            assert!(!may_ask(&mcp, stdin, stderr), "{stdin} {stderr}");
        }
        for command in [&run, &bench] {
            assert!(may_ask(command, true, true));
            assert!(!may_ask(command, false, true), "piped stdin cannot answer");
            assert!(
                !may_ask(command, true, false),
                "nowhere to show the question"
            );
        }
    }

    fn ready(session: Session, backend: Session, how: How) -> Outcome {
        Outcome::Ready {
            session,
            how,
            control: Control {
                backend,
                note: None,
            },
        }
    }

    fn unsupported(how: How) -> Outcome {
        Outcome::Unsupported {
            session: Session::Wayland,
            how,
            reason: "no wayland in this build".into(),
        }
    }

    fn unreachable() -> Outcome {
        Outcome::Unreachable {
            reason: "WAYLAND_DISPLAY=wayland-9 set, but nothing answers there".into(),
        }
    }

    fn disagree() -> Outcome {
        Outcome::NeedsChoice {
            reason: "they disagree".into(),
            fallback: Some(Session::X11),
        }
    }

    fn typo() -> Outcome {
        Outcome::NeedsChoice {
            reason: "DESKDIVE_SESSION: 'mir' is not 'wayland' or 'x11'".into(),
            fallback: None,
        }
    }

    fn no_display(plan: &Plan) -> bool {
        matches!(plan, Plan::NoDisplay(_))
    }

    #[test]
    fn commands_that_work_without_a_desktop_keep_working_when_none_is_usable() {
        let detected = || How::Detected("WAYLAND_DISPLAY=wayland-1".into());
        // No display, a dead one, or a build that cannot drive the one found.
        for outcome in [
            Outcome::Headless,
            unreachable(),
            unsupported(detected()),
            unsupported(How::Remembered),
        ] {
            for may_ask in [false, true] {
                assert!(
                    no_display(&plan(&outcome, true, false, may_ask)),
                    "{outcome:?}"
                );
            }
            // Commands that need a desktop say why they cannot start.
            assert!(
                matches!(plan(&outcome, false, false, true), Plan::Fail(_)),
                "{outcome:?}"
            );
        }
    }

    #[test]
    fn naming_a_session_that_cannot_be_driven_is_an_error_even_for_mcp() {
        let named = unsupported(How::Requested("--session"));
        assert!(matches!(plan(&named, true, true, false), Plan::Fail(_)));
        // The same decision, reached by detection, is not.
        assert!(no_display(&plan(&named, true, false, false)));
    }

    #[test]
    fn a_mistyped_session_is_an_error_without_a_question_even_on_a_terminal() {
        for may_ask in [false, true] {
            for optional in [false, true] {
                let Plan::Fail(message) = plan(&typo(), optional, false, may_ask) else {
                    panic!("a typo must not be asked about");
                };
                assert!(message.contains("'mir'") && message.contains("--session"));
            }
        }
    }

    #[test]
    fn disagreeing_signals_are_asked_about_only_when_someone_can_answer() {
        assert!(matches!(
            plan(&disagree(), false, false, true),
            Plan::Ask(_)
        ));
        for optional in [false, true] {
            assert!(matches!(
                plan(&disagree(), optional, false, false),
                Plan::Assume(Session::X11, _)
            ));
        }
    }

    #[test]
    fn a_decision_that_can_be_driven_is_connected_to() {
        let wayland = ready(Session::Wayland, Session::Wayland, How::Remembered);
        for optional in [false, true] {
            assert_eq!(plan(&wayland, optional, true, false), Plan::Connect);
        }
    }

    #[test]
    fn only_native_wayland_is_forgiven_when_it_fails_to_start() {
        let detected = || How::Detected("x".into());
        assert!(needs_wayland(&ready(
            Session::Wayland,
            Session::Wayland,
            detected()
        )));
        assert!(needs_wayland(&unsupported(detected())));
        // XWayland driven as X11, plain X11 and everything else keep failing
        // loudly, as they always did.
        assert!(!needs_wayland(&ready(
            Session::Wayland,
            Session::X11,
            detected()
        )));
        assert!(!needs_wayland(&ready(
            Session::X11,
            Session::X11,
            detected()
        )));
        assert!(!needs_wayland(&Outcome::Headless));
        assert!(!needs_wayland(&unreachable()));
    }

    #[test]
    fn host_keeps_a_bare_vllm_route_without_cloud_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        let mut app = AppConfig::from_toml_str(
            "version=1\n[routing]\nbrain='peer'\n[providers.peer]\nkind='vllm'",
        )
        .unwrap();
        configure_host_roles(&mut app, &store, false).unwrap();
        assert_eq!(app.routing.brain.provider(), "peer");
        deskdive::models::routing::build_models_for_app(&app, &store).unwrap();
    }

    #[test]
    fn runtime_prices_the_catalog_default_and_shares_the_session_limit() {
        use deskdive::config::SecretValue;
        use deskdive::models::brain::Usage;
        let dir = tempfile::tempdir().unwrap();
        let store = EnvFileStore::new(dir.path().join("env"));
        store.store("fixture", &SecretValue::new("test")).unwrap();
        let app = AppConfig::from_toml_str(
            r#"
            version=1
            [routing]
            brain = "work"
            [providers.work]
            kind = "gemini"
            credential_name = "fixture"
            [control]
            max_session_micro_usd=10
        "#,
        )
        .unwrap();
        let ledger = Arc::new(JsonlLedger::new(dir.path().join("ledger")).unwrap());
        let (_, runtime, _) = bind_runtime(&app, &store, ledger).unwrap();
        let price = runtime.pricing.unwrap()(Usage {
            input_tokens: 1000,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(price, 750);
        let meter = runtime.session_meter.unwrap();
        assert!(!meter.exceeded());
        meter.record_micro_usd(price);
        assert!(meter.exceeded());
        let (_, provider, model) = runtime.telemetry.unwrap();
        assert_eq!(
            (provider.as_str(), model.as_str()),
            ("gemini", "gemini-4-live")
        );
    }
}
