//! Launch/day release checks, signed package staging, and installation after Snail exits.

use crate::crash::SpawnGuarded as _;
use anyhow::{Context as _, Result, ensure};
use chrono::Utc;
use gpui_kit::*;
use snail_core::{
    paths::Paths,
    release::{Feed, Release, Staged},
};
use snail_ui::{tr, words};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const FEED: &str = "https://github.com/s4njee/snail/releases/latest/download/snail-update.json";
const CURRENT: &str = env!("CARGO_PKG_VERSION");
const PUBLIC_KEY: Option<&str> = option_env!("SNAIL_UPDATE_PUBLIC_KEY");
const REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

enum Install {
    #[cfg(target_os = "linux")]
    AppImage(PathBuf),
    #[cfg(target_os = "macos")]
    MacApp(PathBuf),
    #[cfg(target_os = "windows")]
    WindowsSetup,
}

pub(crate) enum State {
    Disabled,
    Checking,
    Current,
    Available(Release),
    Downloading,
    Ready(Staged),
    Failed(String),
}

pub struct UpdateHub {
    feed: Option<Feed>,
    directory: PathBuf,
    install_log: PathBuf,
    install: Option<Install>,
    pub(crate) state: State,
    _quit: Subscription,
    _poll: Task<()>,
}
struct Global(Entity<UpdateHub>);
impl gpui_kit::Global for Global {}

impl UpdateHub {
    pub fn install(paths: &Paths, enabled: bool, cx: &mut App) {
        let feed = if enabled {
            PUBLIC_KEY.filter(|key| !key.is_empty()).and_then(|key| {
                let url = option_env!("SNAIL_UPDATE_FEED").unwrap_or(FEED);
                match Feed::new(url, key, CURRENT) {
                    Ok(feed) => Some(feed),
                    Err(error) => {
                        log::warn!("Updates disabled: {error:#}");
                        None
                    }
                }
            })
        } else {
            None
        };
        let directory = paths.cache.join("updates");
        let install_log = paths.log.join("update-install.log");
        let hub = cx.new(|cx| {
            let quit = cx.on_app_quit(|this: &mut Self, _| {
                this.quit_install();
                std::future::ready(())
            });
            let poll = cx.spawn(async move |this, cx| {
                loop {
                    if this.update(cx, |this, cx| this.check(cx)).is_err() {
                        break;
                    }
                    cx.background_executor().timer(REFRESH).await;
                }
            });
            Self {
                state: if feed.is_some() {
                    State::Current
                } else {
                    State::Disabled
                },
                feed,
                directory,
                install_log,
                install: destination(),
                _quit: quit,
                _poll: poll,
            }
        });
        cx.set_global(Global(hub));
    }

    pub(crate) fn global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<Global>().map(|global| global.0.clone())
    }

    pub(crate) fn can_install(&self, release: &Release) -> bool {
        self.install.is_some() && release.manifest().artifacts.contains_key(&platform())
    }

    pub(crate) fn check(&mut self, cx: &mut Context<Self>) {
        let Some(feed) = self.feed.clone() else {
            return;
        };
        if matches!(
            self.state,
            State::Checking | State::Downloading | State::Ready(_)
        ) {
            return;
        }
        self.state = State::Checking;
        let dir = self.directory.clone();
        let can_install = self.install.is_some();
        let task = cx.background_executor().spawn_guarded(async move {
            let now = Utc::now().timestamp();
            if can_install {
                match feed.pending(&platform(), &dir, now) {
                    Ok(Some(staged)) => return Ok(State::Ready(staged)),
                    Ok(None) => {}
                    Err(error) => {
                        log::warn!("Staged update no longer usable: {error:#}");
                        let _ = std::fs::remove_file(dir.join("pending.json"));
                    }
                }
            }
            Ok::<_, anyhow::Error>(feed.check(now)?.map_or(State::Current, State::Available))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.state = match result {
                    Ok(state) => state,
                    Err(error) => State::Failed(words::error_text(&error)),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn stage(&mut self, cx: &mut Context<Self>) {
        let (State::Available(release), Some(feed)) = (&self.state, self.feed.clone()) else {
            return;
        };
        if !self.can_install(release) {
            return;
        }
        let release = release.clone();
        let dir = self.directory.clone();
        self.state = State::Downloading;
        let task = cx.background_executor().spawn_guarded(async move {
            feed.stage(&release, &platform(), &dir, Utc::now().timestamp())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.state = match result {
                    Ok(staged) => State::Ready(staged),
                    Err(error) => State::Failed(words::error_text(&error)),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn cancel(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state, State::Ready(_)) {
            return;
        }
        if let Err(error) = std::fs::remove_file(self.directory.join("pending.json"))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            self.state = State::Failed(tr!("Could not discard the update: {error}", error = error));
            cx.notify();
            return;
        }
        self.state = State::Current;
        cx.notify();
    }

    pub(crate) fn manual_update_help(&self) -> &'static str {
        if Path::new("/.flatpak-info").exists() {
            "Flatpak manages installation. Update Snail in your Software Center or using flatpak update."
        } else {
            "This copy isn't installed through a self-updating package. Open the signed release's download page."
        }
    }

    fn quit_install(&self) {
        let (State::Ready(staged), Some(install)) = (&self.state, &self.install) else {
            return;
        };
        if staged.expires <= Utc::now().timestamp() {
            return;
        }
        if let Err(error) = launch(install, staged, &self.install_log) {
            log::warn!("Could not start the verified update installer: {error:#}");
        }
    }
}

fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn destination() -> Option<Install> {
    #[cfg(target_os = "linux")]
    {
        if Path::new("/.flatpak-info").exists() {
            return None;
        }
        let file = PathBuf::from(std::env::var_os("APPIMAGE")?);
        if !file.is_absolute()
            || std::fs::symlink_metadata(&file)
                .ok()?
                .file_type()
                .is_symlink()
        {
            return None;
        }
        file.is_file().then_some(Install::AppImage(file))
    }
    #[cfg(target_os = "macos")]
    {
        let binary = std::env::current_exe().ok()?;
        let app = binary.parent()?.parent()?.parent()?;
        (app.extension()?.eq_ignore_ascii_case("app")
            && !app.to_string_lossy().contains("/AppTranslocation/"))
        .then(|| Install::MacApp(app.to_path_buf()))
    }
    #[cfg(target_os = "windows")]
    {
        let executable = std::env::current_exe().ok()?;
        let marker = executable.parent()?.join(".snail-installed");
        marker.is_file().then_some(Install::WindowsSetup)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

fn launch(install: &Install, staged: &Staged, log: &Path) -> Result<()> {
    ensure!(staged.path.is_file(), "The staged installer is missing.");
    let stdout = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)?;
    let stderr = stdout.try_clone()?;
    let pid = std::process::id().to_string();
    let mut command = match install {
        #[cfg(target_os = "linux")]
        Install::AppImage(app) => {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                include_str!("updates/install-appimage.sh"),
                "snail-update",
                &pid,
            ])
            .arg(&staged.path)
            .arg(&staged.digest)
            .arg(app);
            cmd
        }
        #[cfg(target_os = "macos")]
        Install::MacApp(app) => {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                include_str!("updates/install-mac.sh"),
                "snail-update",
                &pid,
            ])
            .arg(&staged.path)
            .arg(&staged.digest)
            .arg(app);
            cmd
        }
        #[cfg(target_os = "windows")]
        Install::WindowsSetup => {
            use std::os::windows::process::CommandExt;
            let root = PathBuf::from(
                std::env::var_os("SystemRoot").context("Missing Windows system directory")?,
            );
            let mut cmd = Command::new(root.join("System32/WindowsPowerShell/v1.0/powershell.exe"));
            cmd.creation_flags(0x08000000)
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    include_str!("updates/install-windows.ps1"),
                ])
                .env("SNAIL_QUITTING_PID", &pid)
                .env("SNAIL_STAGED_INSTALLER", &staged.path)
                .env("SNAIL_STAGED_SHA256", &staged.digest);
            cmd
        }
    };
    command
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()
        .context("Could not launch the installer")?;
    Ok(())
}
