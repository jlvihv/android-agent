use serde::Serialize;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const DEFAULT_GEOMETRY: &str = "1920x1080";
const INSTALL_HINT: &str = "未检测到 Xvnc / Xtigervnc 或 Xvfb，无头 Linux 无法自动启动虚拟桌面。安装建议：Arch 用 sudo pacman -S --needed tigervnc openbox；Debian/Ubuntu 用 sudo apt install -y tigervnc-standalone-server openbox";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VirtualDesktopStatus {
    /// 当前主机是否已安装可用后端（如 Xvnc / Xtigervnc / Xvfb+x11vnc），可随时按需启动。
    pub available: bool,
    pub active: bool,
    pub display: Option<String>,
    pub vnc: bool,
    pub geometry: Option<String>,
    pub backend: Option<String>,
    pub wm: Option<String>,
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChromeLaunchInfo {
    pub already_running: bool,
    pub binary: String,
    pub display: String,
    pub profile: String,
    pub extension_loaded: bool,
}

pub struct VirtualDesktop {
    status: VirtualDesktopStatus,
    vnc_port: Option<u16>,
    children: Mutex<Vec<Child>>,
    chrome: Mutex<Option<Child>>,
}

/// 当前环境是否允许启用虚拟桌面（Linux 下默认 `auto` 为按需启用；`on` 强制启用；`off` 禁用）。
pub fn supported() -> bool {
    let mode = parse_mode(std::env::var("AGENT_VIRTUAL_DISPLAY").ok().as_deref());
    is_supported(mode, cfg!(target_os = "linux"))
}

/// 探测本机虚拟桌面可用性（不拉起任何进程），供 `/api/health` 与 `/api/desktop/status` 在待机态返回。
pub fn probe_status() -> Option<VirtualDesktopStatus> {
    if !supported() {
        return None;
    }
    let geometry = configured_geometry();
    let backend = detect_backend_name();
    let available = backend.is_some();
    let hint = if available {
        None
    } else {
        Some(INSTALL_HINT.to_string())
    };
    Some(VirtualDesktopStatus {
        available,
        active: false,
        display: None,
        vnc: false,
        geometry: Some(geometry),
        backend,
        wm: None,
        hint,
    })
}

impl VirtualDesktop {
    /// 启动期自动拉起：
    /// - `auto`（默认）：无头 Linux（既无 `DISPLAY` 也无 `WAYLAND_DISPLAY`）自动拉起，保证 GUI/Chrome 随时可用；有物理桌面时待机，由 Web UI 按需拉起。
    /// - `on`：无论环境如何，启动时立即拉起。
    /// - `off`：禁用。
    pub fn auto_start() -> Option<Self> {
        let mode = parse_mode(std::env::var("AGENT_VIRTUAL_DISPLAY").ok().as_deref());
        let has_display = env_non_empty("DISPLAY") || env_non_empty("WAYLAND_DISPLAY");
        if !should_auto_start_on_boot(mode, cfg!(target_os = "linux"), has_display) {
            return None;
        }
        Some(Self::start_now())
    }

    /// 按需立即拉起虚拟桌面（无论宿主当前是否有 `DISPLAY`）。
    pub fn start_now() -> Self {
        let geometry = configured_geometry();
        Self::start_with_geometry(&geometry)
    }

    #[cfg(test)]
    pub fn for_test(display: &str, vnc_port: Option<u16>) -> Self {
        Self {
            status: VirtualDesktopStatus {
                available: true,
                active: true,
                display: Some(display.to_string()),
                vnc: vnc_port.is_some(),
                geometry: Some(DEFAULT_GEOMETRY.to_string()),
                backend: Some("test".to_string()),
                wm: None,
                hint: None,
            },
            vnc_port,
            children: Mutex::new(Vec::new()),
            chrome: Mutex::new(None),
        }
    }

    pub fn status(&self) -> VirtualDesktopStatus {
        self.status.clone()
    }

    pub fn display(&self) -> Option<&str> {
        self.status.display.as_deref()
    }

    pub fn vnc_port(&self) -> Option<u16> {
        self.vnc_port
    }

    fn start_with_geometry(geometry: &str) -> Self {
        let Some(display_num) = find_free_display(99, 199) else {
            return Self::inactive("无法分配空闲的 X11 DISPLAY 编号（:99–:199 均已被占用）");
        };
        let display = format!(":{display_num}");

        // Debian/Ubuntu 叫 Xtigervnc，Arch 等上游发行版叫 Xvnc
        if let Some(xvnc) = find_in_path("Xtigervnc").or_else(|| find_in_path("Xvnc")) {
            if let Some(vd) = Self::try_xtigervnc(&xvnc, display_num, &display, geometry) {
                return vd;
            }
        }

        if let Some(xvfb) = find_in_path("Xvfb") {
            if let Some(vd) = Self::try_xvfb(&xvfb, display_num, &display, geometry) {
                return vd;
            }
        }

        Self::inactive(INSTALL_HINT)
    }

    fn inactive(hint: impl Into<String>) -> Self {
        Self {
            status: VirtualDesktopStatus {
                available: detect_backend_name().is_some(),
                active: false,
                display: None,
                vnc: false,
                geometry: Some(configured_geometry()),
                backend: detect_backend_name(),
                wm: None,
                hint: Some(hint.into()),
            },
            vnc_port: None,
            children: Mutex::new(Vec::new()),
            chrome: Mutex::new(None),
        }
    }

    fn try_xtigervnc(
        bin: &PathBuf,
        display_num: u16,
        display: &str,
        geometry: &str,
    ) -> Option<Self> {
        let port = find_free_port()?;
        let bin_name = bin
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Xvnc")
            .to_string();
        let mut child = Command::new(bin)
            .args([
                display,
                "-geometry",
                geometry,
                "-depth",
                "24",
                "-localhost",
                "-SecurityTypes",
                "None",
                "-rfbport",
                &port.to_string(),
                "-nolisten",
                "tcp",
                "-AlwaysShared",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .ok()?;

        if !wait_for_tcp(port, &mut child, Duration::from_secs(3)) {
            let _ = child.kill();
            if let Ok(out) = child.wait_with_output() {
                let err = String::from_utf8_lossy(&out.stderr);
                let err = err.trim();
                if !err.is_empty() {
                    tracing::warn!("{bin_name} 启动失败: {err}");
                }
            }
            return None;
        }
        // 释放 stderr 管道，避免子进程后续写满管道缓冲区阻塞
        drop(child.stderr.take());

        // Wait briefly for the X11 unix socket as well (best-effort; Xvnc/Xtigervnc creates it alongside RFB).
        let _ = wait_for_x_socket(display_num, &mut child, Duration::from_millis(500));

        let mut children = vec![child];
        let wm = spawn_wm(display, &mut children);

        Some(Self {
            status: VirtualDesktopStatus {
                available: true,
                active: true,
                display: Some(display.to_string()),
                vnc: true,
                geometry: Some(geometry.to_string()),
                backend: Some(bin_name),
                wm,
                hint: None,
            },
            vnc_port: Some(port),
            children: Mutex::new(children),
            chrome: Mutex::new(None),
        })
    }

    fn try_xvfb(bin: &PathBuf, display_num: u16, display: &str, geometry: &str) -> Option<Self> {
        let screen = format!("{geometry}x24");
        let mut child = Command::new(bin)
            .args([display, "-screen", "0", &screen, "-nolisten", "tcp"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        if !wait_for_x_socket(display_num, &mut child, Duration::from_secs(3)) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }

        let mut children = vec![child];
        let wm = spawn_wm(display, &mut children);

        let mut vnc_port = None;
        let mut backend = "Xvfb".to_string();
        let mut hint = None;

        if let Some(x11vnc) = find_in_path("x11vnc") {
            if let Some(port) = find_free_port() {
                if let Ok(mut vnc_child) = Command::new(x11vnc)
                    .args([
                        "-display",
                        display,
                        "-localhost",
                        "-rfbport",
                        &port.to_string(),
                        "-nopw",
                        "-forever",
                        "-shared",
                        "-noxdamage",
                        "-quiet",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    if wait_for_tcp(port, &mut vnc_child, Duration::from_secs(3)) {
                        vnc_port = Some(port);
                        backend = "Xvfb+x11vnc".to_string();
                        children.push(vnc_child);
                    } else {
                        let _ = vnc_child.kill();
                        let _ = vnc_child.wait();
                    }
                }
            }
        }

        if vnc_port.is_none() {
            hint = Some(
                "虚拟屏幕已通过 Xvfb 启动，但未检测到 x11vnc，Web 远程桌面不可用。可安装 tigervnc-standalone-server 或 x11vnc 启用。"
                    .to_string(),
            );
        }

        Some(Self {
            status: VirtualDesktopStatus {
                available: vnc_port.is_some(),
                active: true,
                display: Some(display.to_string()),
                vnc: vnc_port.is_some(),
                geometry: Some(geometry.to_string()),
                backend: Some(backend),
                wm,
                hint,
            },
            vnc_port,
            children: Mutex::new(children),
            chrome: Mutex::new(None),
        })
    }

    /// 托管的 Chrome 是否仍在运行。
    pub fn chrome_running(&self) -> bool {
        let Ok(mut guard) = self.chrome.lock() else {
            return false;
        };
        if let Some(child) = guard.as_mut() {
            match child.try_wait() {
                Ok(None) => return true,
                _ => {
                    *guard = None;
                }
            }
        }
        false
    }

    /// 在当前虚拟桌面里一键启动带界面的 Chrome（独立用户目录 + 强制 X11 + 自动加载内置扩展）。
    pub fn launch_chrome(&self, url: Option<&str>) -> Result<ChromeLaunchInfo, String> {
        let display = self
            .status
            .display
            .clone()
            .ok_or_else(|| "虚拟桌面未处于运行状态，无法启动 Chrome".to_string())?;
        let bin = find_chrome_binary().ok_or_else(|| {
            "未检测到 Chromium / Chrome。安装建议：Arch 用 sudo pacman -S --needed chromium；Debian/Ubuntu 用 sudo apt install -y chromium".to_string()
        })?;
        let bin_name = bin
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("chromium")
            .to_string();

        let profile = crate::desktop::data_root().join("chrome-profile");
        let _ = std::fs::create_dir_all(&profile);

        let ext_dir = crate::desktop::browser_extension_dir();
        let extension_loaded = ext_dir.join("manifest.json").is_file();

        let mut guard = self
            .chrome
            .lock()
            .map_err(|_| "无法锁定 Chrome 进程状态".to_string())?;

        // 若已有托管 Chrome 在运行：带 url 时往同一 profile 发新标签，不带 url 直接返回
        if let Some(child) = guard.as_mut() {
            if matches!(child.try_wait(), Ok(None)) {
                if let Some(u) = url.map(str::trim).filter(|s| !s.is_empty()) {
                    let mut cmd = build_chrome_cmd(&bin, &display, &profile, &ext_dir, extension_loaded, Some(u));
                    let _ = cmd.spawn();
                }
                return Ok(ChromeLaunchInfo {
                    already_running: true,
                    binary: bin_name,
                    display,
                    profile: profile.display().to_string(),
                    extension_loaded,
                });
            }
            *guard = None;
        }

        let target_url = url.map(str::trim).filter(|s| !s.is_empty()).or(Some("about:blank"));
        let mut child = build_chrome_cmd(&bin, &display, &profile, &ext_dir, extension_loaded, target_url)
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("启动 {bin_name} 失败：{e}"))?;

        // 等一小会确认没有秒退（如缺库或参数报错）
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                let err = child
                    .wait_with_output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                    .unwrap_or_default();
                let msg = if err.is_empty() {
                    format!("{bin_name} 启动后立即退出")
                } else {
                    format!("{bin_name} 启动失败：{err}")
                };
                return Err(msg);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(child.stderr.take());
        *guard = Some(child);

        Ok(ChromeLaunchInfo {
            already_running: false,
            binary: bin_name,
            display,
            profile: profile.display().to_string(),
            extension_loaded,
        })
    }

    /// 关闭托管的 Chrome 进程。
    pub fn stop_chrome(&self) -> bool {
        let Ok(mut guard) = self.chrome.lock() else {
            return false;
        };
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
            return true;
        }
        false
    }
}

impl Drop for VirtualDesktop {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.chrome.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Ok(mut guard) = self.children.lock() {
            // Stop in reverse order (WM/x11vnc first, X server last).
            for mut child in guard.drain(..).rev() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn find_chrome_binary() -> Option<PathBuf> {
    for name in [
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "brave",
    ] {
        if let Some(p) = find_in_path(name) {
            return Some(p);
        }
    }
    None
}

fn build_chrome_cmd(
    bin: &PathBuf,
    display: &str,
    profile: &std::path::Path,
    ext_dir: &std::path::Path,
    load_ext: bool,
    url: Option<&str>,
) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env("DISPLAY", display)
        .env_remove("WAYLAND_DISPLAY")
        .env("XDG_SESSION_TYPE", "x11")
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-dev-shm-usage")
        .arg("--start-maximized")
        .arg("--ozone-platform=x11")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if load_ext {
        let ext = ext_dir.display().to_string();
        cmd.arg(format!("--disable-extensions-except={ext}"));
        cmd.arg(format!("--load-extension={ext}"));
    }
    if is_root() {
        cmd.arg("--no-sandbox");
    }
    if let Some(u) = url {
        cmd.arg(u);
    }
    cmd
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .and_then(|l| l.split_whitespace().nth(2))
                    .map(|euid| euid == "0")
            })
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn spawn_wm(display: &str, children: &mut Vec<Child>) -> Option<String> {
    for name in ["openbox", "fluxbox"] {
        if let Some(bin) = find_in_path(name) {
            if let Ok(child) = Command::new(bin)
                .env("DISPLAY", display)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                children.push(child);
                return Some(name.to_string());
            }
        }
    }
    None
}

fn configured_geometry() -> String {
    parse_geometry(
        std::env::var("AGENT_VIRTUAL_DISPLAY_GEOMETRY")
            .ok()
            .as_deref(),
    )
}

fn detect_backend_name() -> Option<String> {
    if find_in_path("Xtigervnc").is_some() {
        return Some("Xtigervnc".to_string());
    }
    if find_in_path("Xvnc").is_some() {
        return Some("Xvnc".to_string());
    }
    if find_in_path("Xvfb").is_some() && find_in_path("x11vnc").is_some() {
        return Some("Xvfb+x11vnc".to_string());
    }
    None
}

fn parse_mode(raw: Option<&str>) -> Mode {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("off" | "0" | "false" | "no" | "disabled") => Mode::Off,
        Some("on" | "1" | "true" | "yes" | "force" | "enabled") => Mode::On,
        _ => Mode::Auto,
    }
}

fn env_non_empty(key: &str) -> bool {
    std::env::var(key)
        .ok()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

fn is_supported(mode: Mode, is_linux: bool) -> bool {
    match mode {
        Mode::Off => false,
        Mode::On => true,
        Mode::Auto => is_linux,
    }
}

fn should_auto_start_on_boot(mode: Mode, is_linux: bool, has_display: bool) -> bool {
    match mode {
        Mode::Off => false,
        Mode::On => true,
        Mode::Auto => is_linux && !has_display,
    }
}

fn parse_geometry(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return DEFAULT_GEOMETRY.to_string();
    };
    let Some((w, h)) = s.split_once('x').or_else(|| s.split_once('X')) else {
        return DEFAULT_GEOMETRY.to_string();
    };
    let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) else {
        return DEFAULT_GEOMETRY.to_string();
    };
    if (320..=7680).contains(&w) && (240..=4320).contains(&h) {
        format!("{w}x{h}")
    } else {
        DEFAULT_GEOMETRY.to_string()
    }
}

fn find_free_display(start: u16, end: u16) -> Option<u16> {
    for n in start..=end {
        let sock = format!("/tmp/.X11-unix/X{n}");
        let lock = format!("/tmp/.X{n}-lock");
        if !std::path::Path::new(&sock).exists() && !std::path::Path::new(&lock).exists() {
            return Some(n);
        }
    }
    None
}

fn find_free_port() -> Option<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").ok()?;
    Some(listener.local_addr().ok()?.port())
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for extra in ["/usr/bin", "/usr/local/bin"] {
        let p = PathBuf::from(extra);
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    for dir in dirs {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn wait_for_tcp(port: u16, child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn wait_for_x_socket(display_num: u16, child: &mut Child, timeout: Duration) -> bool {
    let sock = format!("/tmp/.X11-unix/X{display_num}");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        if std::path::Path::new(&sock).exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mode_handles_variants() {
        assert_eq!(parse_mode(None), Mode::Auto);
        assert_eq!(parse_mode(Some("")), Mode::Auto);
        assert_eq!(parse_mode(Some("auto")), Mode::Auto);
        assert_eq!(parse_mode(Some("on")), Mode::On);
        assert_eq!(parse_mode(Some("TRUE")), Mode::On);
        assert_eq!(parse_mode(Some("1")), Mode::On);
        assert_eq!(parse_mode(Some("off")), Mode::Off);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("false")), Mode::Off);
    }

    #[test]
    fn mode_support_and_boot_rules() {
        assert!(is_supported(Mode::Auto, true));
        assert!(!is_supported(Mode::Auto, false));
        assert!(is_supported(Mode::On, false));
        assert!(!is_supported(Mode::Off, true));

        assert!(should_auto_start_on_boot(Mode::Auto, true, false));
        assert!(!should_auto_start_on_boot(Mode::Auto, true, true));
        assert!(!should_auto_start_on_boot(Mode::Auto, false, false));
        assert!(should_auto_start_on_boot(Mode::On, false, true));
        assert!(!should_auto_start_on_boot(Mode::Off, true, false));
    }

    #[test]
    fn parse_geometry_validates_bounds() {
        assert_eq!(parse_geometry(None), "1920x1080");
        assert_eq!(parse_geometry(Some("1280x720")), "1280x720");
        assert_eq!(parse_geometry(Some("2560X1440")), "2560x1440");
        assert_eq!(parse_geometry(Some("100x100")), "1920x1080");
        assert_eq!(parse_geometry(Some("invalid")), "1920x1080");
    }

    #[test]
    fn find_free_port_returns_ephemeral_port() {
        let port = find_free_port().expect("ephemeral port");
        assert!(port > 0);
    }
}
