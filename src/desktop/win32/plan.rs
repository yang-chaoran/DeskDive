//! Windows input and app selection rules, independent of the calling thread's DPI and layout.
use std::path::PathBuf;

use super::{DesktopError, FocusCandidate, FocusMatch, Rect, focus::executable_basename};

pub fn pill_hit(region: Option<Rect>, x: i32, y: i32) -> bool {
    region.is_some_and(|r| r.contains(x, y))
}

/// Upload only the intersections. The compositor takes a single bounding box.
pub fn dirty_union(
    width: u32,
    height: u32,
    damage: &[Rect],
    mut upload: impl FnMut(Rect),
) -> Option<Rect> {
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for r in damage {
        let x = r.x.max(0) as u32;
        let y = r.y.max(0) as u32;
        let end_x = (r.x.saturating_add_unsigned(r.width).max(0) as u32).min(width);
        let end_y = (r.y.saturating_add_unsigned(r.height).max(0) as u32).min(height);
        if x >= end_x || y >= end_y {
            continue;
        }
        upload(Rect {
            x: x as i32,
            y: y as i32,
            width: end_x - x,
            height: end_y - y,
        });
        left = left.min(x);
        top = top.min(y);
        right = right.max(end_x);
        bottom = bottom.max(end_y);
    }
    (right > left).then(|| Rect {
        x: left as i32,
        y: top as i32,
        width: right - left,
        height: bottom - top,
    })
}

/// Convert a clipped rectangle between equal-size premultiplied surfaces.
pub fn copy_bgra(dst: &mut [u8], src: &[u8], width: u32, r: Rect) {
    let dst = dst.as_chunks_mut::<4>().0;
    let src = src.as_chunks::<4>().0;
    for y in r.y as usize..r.y as usize + r.height as usize {
        let start = y * width as usize + r.x as usize;
        let row = start..start + r.width as usize;
        for (out, &[red, green, blue, alpha]) in dst[row.clone()].iter_mut().zip(&src[row]) {
            *out = [blue, green, red, alpha];
        }
    }
}

#[cfg(any(target_os = "windows", test))]
pub(super) fn edit_style_editable(style: i32, last_error: u32) -> Option<bool> {
    const ES_READONLY: i32 = 0x0800;
    (style != 0 || last_error == 0).then_some(style & ES_READONLY == 0)
}

#[cfg(any(target_os = "windows", test))]
pub(super) mod overlay_presses {
    use std::collections::VecDeque;
    use tokio::time::Instant;

    pub struct OverlayPress {
        pub window: usize,
        pub time: u32,
        pub x: i32,
        pub y: i32,
        pub at: Instant,
    }

    pub fn record(queue: &mut VecDeque<OverlayPress>, press: OverlayPress) {
        if queue.len() == 16 {
            queue.pop_front();
        }
        queue.push_back(press);
    }

    pub fn take(
        queue: &mut VecDeque<OverlayPress>,
        window: usize,
        time: u32,
        x: i32,
        y: i32,
    ) -> Option<Instant> {
        let index = queue
            .iter()
            .position(|p| (p.window, p.time, p.x, p.y) == (window, time, x, y))?;
        queue.remove(index).map(|p| p.at)
    }
}

/// Preserve layout-specific strokes until their individual key-ups succeed.
#[derive(Default)]
pub struct Keys<T>(Vec<(String, Vec<T>)>);

impl<T: Copy> Keys<T> {
    pub fn held(&self, key: &str) -> bool {
        self.0.iter().any(|(name, _)| name == key)
    }

    pub fn strokes(&self) -> impl Iterator<Item = &T> {
        self.0.iter().flat_map(|(_, strokes)| strokes)
    }

    pub fn press<E>(
        &mut self,
        key: &str,
        strokes: impl IntoIterator<Item = T>,
        mut send: impl FnMut(T, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut held = Vec::new();
        for stroke in strokes {
            if let Err(error) = send(stroke, true) {
                let _ = Self::unwind(&mut held, |s| send(s, false));
                if !held.is_empty() {
                    self.0.push((key.to_owned(), held));
                }
                return Err(error);
            }
            held.push(stroke);
        }
        if !held.is_empty() {
            self.0.push((key.to_owned(), held));
        }
        Ok(())
    }

    pub fn release<E>(&mut self, key: &str, up: impl FnMut(T) -> Result<(), E>) -> Result<(), E> {
        if let Some(index) = self.0.iter().position(|(name, _)| name == key) {
            Self::unwind(&mut self.0[index].1, up)?;
            self.0.remove(index);
        }
        Ok(())
    }

    fn unwind<E>(held: &mut Vec<T>, mut up: impl FnMut(T) -> Result<(), E>) -> Result<(), E> {
        let mut result = Ok(());
        for index in (0..held.len()).rev() {
            match up(held[index]) {
                Ok(()) => {
                    held.remove(index);
                }
                Err(error) => result = Err(error),
            }
        }
        result
    }
}

/// Aim at the center of an addressable physical pixel in SendInput's 16-bit axis.
/// The virtual desktop can start to the left of or above the primary display.
pub fn absolute(pixel: i32, origin: i32, extent: u32) -> Result<i32, DesktopError> {
    let offset = i64::from(pixel) - i64::from(origin);
    if !(0..i64::from(extent)).contains(&offset) || extent > 65536 {
        return Err(DesktopError::InvalidInput(format!(
            "Screen coordinate {pixel}"
        )));
    }
    let offset = offset as u64;
    let extent = u64::from(extent);
    let first = (offset << 16).div_ceil(extent);
    let center = ((2 * offset + 1) << 15) / extent;
    Ok(center.max(first) as i32)
}

// WinUser.h defines VK_PRIOR through VK_DOWN consecutively, followed by
// VK_INSERT / VK_DELETE in a separate range. Some layouts omit the E0 prefix
// for these keys, leaving a scan code shared with the numeric keypad.
pub fn is_extended_key(vk: u16, scan: u32) -> bool {
    matches!(vk, 0x21..=0x28 | 0x2d | 0x2e | 0xa5) || scan >> 8 == 0xe0
}

/// Decode the modifier byte of VkKeyScan[Ex]W. AltGr is reported as Ctrl+Alt.
/// Skip modifiers already pressed by the surrounding chord or the user.
pub fn symbol_keys(code: i16, held: impl Fn(u16) -> bool) -> Option<Vec<u16>> {
    const SHIFT: u16 = 0x10;
    const CTRL: u16 = 0x11;
    const ALT: u16 = 0x12;
    const RIGHT_ALT: u16 = 0xa5;
    let [vk, modifiers] = code.to_le_bytes();
    if modifiers & !7 != 0 || vk == 0 || vk == 0xff {
        return None;
    }
    let mut keys = Vec::with_capacity(4);
    if modifiers & 2 != 0 && !held(CTRL) {
        keys.push(CTRL);
    }
    if modifiers & 4 != 0 && !held(ALT) && !held(RIGHT_ALT) {
        keys.push(if modifiers & 2 != 0 { RIGHT_ALT } else { ALT });
    }
    if modifiers & 1 != 0 && !held(SHIFT) {
        keys.push(SHIFT);
    }
    keys.push(u16::from(vk));
    Some(keys)
}

/// Only publish a complete snapshot. EnumWindows can fail after calling the
/// collector, when a partial list could make an ambiguous target look unique.
pub fn enumerate_windows(
    enumerate: impl FnOnce(&mut Vec<FocusCandidate>) -> i32,
) -> Result<Vec<FocusCandidate>, DesktopError> {
    let mut windows = Vec::new();
    if enumerate(&mut windows) == 0 {
        return Err(DesktopError::Backend(format!(
            "EnumWindows failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(windows)
}

/// A denied or unsettled activation is a failure. The backend reserves
/// Ok(false) for platforms without direct window-ID activation.
pub fn activation_result(
    target: usize,
    accepted: bool,
    foreground: usize,
) -> Result<bool, DesktopError> {
    if target == 0 {
        return Err(DesktopError::InvalidInput("Null Windows window ID".into()));
    }
    if !accepted {
        return Err(DesktopError::Backend(format!(
            "SetForegroundWindow refused window {target:#x}"
        )));
    }
    if foreground != target {
        let actual = match foreground {
            0 => "unavailable".to_owned(),
            hwnd => format!("{hwnd:#x}"),
        };
        return Err(DesktopError::Backend(format!(
            "Expected foreground window {target:#x}, observed {actual}"
        )));
    }
    Ok(true)
}

/// A single installed application or a local executable, never a command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppTarget<'a> {
    Name(&'a str),
    Executable(&'a str),
}

pub fn app_target(input: &str) -> Result<AppTarget<'_>, DesktopError> {
    let invalid = || DesktopError::InvalidInput("Expected an application name or .exe path".into());
    let text = input.trim();
    let value = text
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(text);
    if value.trim().is_empty()
        || value.trim_start().starts_with('-')
        || input.contains(char::is_control)
        || value.contains(['"', '*', '?', '|', '<', '>'])
    {
        return Err(invalid());
    }
    // Get-StartApps can return a known-folder GUID plus a relative suffix.
    // This is an opaque registered ID, never a path to search on disk.
    if let Some((folder, suffix)) = value.split_once('\\')
        && folder.starts_with('{')
        && uuid::Uuid::try_parse(folder).is_ok()
        && !suffix.contains(['/', ':'])
        && suffix
            .split('\\')
            .all(|part| !matches!(part, "" | "." | ".."))
    {
        return Ok(AppTarget::Name(value));
    }
    if value.contains(['/', '\\', ':']) {
        let bytes = value.as_bytes();
        if !bytes[0].is_ascii_alphabetic()
            || bytes.get(1) != Some(&b':')
            || !matches!(bytes.get(2), Some(b'/' | b'\\'))
            || value[2..].contains(':')
            || !value.to_ascii_lowercase().ends_with(".exe")
            || value.split(['/', '\\']).any(|s| s == "..")
        {
            return Err(invalid());
        }
        Ok(AppTarget::Executable(value))
    } else {
        Ok(AppTarget::Name(value))
    }
}

/// Normalize common Chinese and mixed CN/EN Windows desktop application aliases.
pub fn canonical_app_name(name: &str) -> &str {
    let trimmed = name.trim();
    match trimmed.to_lowercase().as_str() {
        "edge"
        | "edge浏览器"
        | "edge 浏览器"
        | "microsoft edge"
        | "microsoft edge浏览器"
        | "microsoft edge 浏览器"
        | "微软edge"
        | "微软 edge"
        | "微软浏览器"
        | "msedge"
        | "msedge.exe" => "msedge",
        "chrome"
        | "chrome浏览器"
        | "chrome 浏览器"
        | "google chrome"
        | "google chrome浏览器"
        | "google chrome 浏览器"
        | "谷歌浏览器"
        | "谷歌chrome"
        | "谷歌 chrome"
        | "chrome.exe" => "chrome",
        "firefox"
        | "firefox浏览器"
        | "firefox 浏览器"
        | "mozilla firefox"
        | "火狐"
        | "火狐浏览器"
        | "firefox.exe" => "firefox",
        "记事本" => "notepad",
        "计算器" => "calc",
        "画图" | "画图板" => "mspaint",
        "资源管理器" | "文件资源管理器" | "文件管理器" | "此电脑" | "我的电脑" => {
            "explorer"
        }
        "任务管理器" => "taskmgr",
        "控制面板" => "control",
        "命令提示符" => "cmd",
        "终端" | "windows terminal" | "windows 终端" | "windows终端" => "wt",
        "windows powershell" => "powershell",
        "截图工具" | "剪贴工具" => "SnippingTool",
        "vscode" | "vs code" | "visual studio code" => "Code",
        "微信" | "wechat" | "weixin" => "Weixin",
        _ => trimmed,
    }
}

fn browser(name: &str) -> Option<(&'static str, &'static [&'static str])> {
    match canonical_app_name(name).to_ascii_lowercase().as_str() {
        "chrome" | "google chrome" | "chrome.exe" => {
            Some(("chrome.exe", &["Google", "Chrome", "Application"]))
        }
        "edge" | "microsoft edge" | "msedge" | "msedge.exe" => {
            Some(("msedge.exe", &["Microsoft", "Edge", "Application"]))
        }
        "firefox" | "mozilla firefox" | "firefox.exe" => {
            Some(("firefox.exe", &["Mozilla Firefox"]))
        }
        "brave" | "brave browser" | "brave.exe" => Some((
            "brave.exe",
            &["BraveSoftware", "Brave-Browser", "Application"],
        )),
        "vivaldi" | "vivaldi.exe" => Some(("vivaldi.exe", &["Vivaldi", "Application"])),
        _ => None,
    }
}

/// Standard per-user and machine installations can be absent from App Paths.
pub fn installed_browser(name: &str, roots: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let (exe, folders) = browser(name)?;
    roots
        .into_iter()
        .filter(|root| root.is_absolute())
        .map(|mut root| {
            root.extend(folders);
            root.join(exe)
        })
        .find(|path| path.is_file())
}

fn executable_name(name: &str) -> Option<String> {
    let normalized = canonical_app_name(name);
    if normalized.contains('\\') {
        None
    } else if let Some((exe, _)) = browser(normalized) {
        Some(exe.to_owned())
    } else if normalized.to_ascii_lowercase().ends_with(".exe") {
        Some(normalized.to_owned())
    } else {
        Some(format!("{normalized}.exe"))
    }
}

/// Search an explicit PATH snapshot before consulting App Paths. Relative and
/// empty PATH entries must not introduce a working-directory search.
pub fn executable(
    name: &str,
    search: &[PathBuf],
    registered: impl FnOnce(&str) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let exe = executable_name(name)?;
    search
        .iter()
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&exe))
        .find(|path| path.is_file())
        .or_else(|| registered(&exe))
}

/// Identify launch candidates by process, never by a page title or shared
/// window class. A unique candidate still needs a foreground ID check.
pub fn pick_launch_window<'a>(
    windows: &'a [FocusCandidate],
    target: &str,
) -> Result<FocusMatch<'a>, DesktopError> {
    let exe = match app_target(target)? {
        AppTarget::Executable(path) => executable_basename(path),
        AppTarget::Name(name) => executable_name(name),
    };
    let Some(exe) = exe else {
        return Ok(FocusMatch::None);
    };
    let matches = windows
        .iter()
        .filter(|window| {
            window
                .app
                .as_deref()
                .is_some_and(|app| app.eq_ignore_ascii_case(&exe))
        })
        .collect();
    Ok(FocusMatch::from_candidates(matches))
}

#[derive(Debug, serde::Deserialize)]
pub struct StartApp {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "AppID")]
    pub id: String,
}

pub fn start_path(id: &str) -> String {
    format!(r"shell:AppsFolder\{id}")
}

/// Prefer an exact registered ID, then an exact display name. Ambiguous
/// substring matches must not start an arbitrary application.
pub fn start_app<'a>(target: &str, apps: &'a [StartApp]) -> Option<&'a str> {
    resolve_start_app(target, apps).ok().flatten()
}

/// Distinguish an ambiguous request from a missing Start entry at launch.
pub fn resolve_start_app<'a>(
    target: &str,
    apps: &'a [StartApp],
) -> Result<Option<&'a str>, DesktopError> {
    let raw_needle = target.trim().to_lowercase();
    if raw_needle.is_empty() {
        return Ok(None);
    }
    let start_alias = match raw_needle.as_str() {
        "vscode" | "vs code" | "code" => Some("visual studio code"),
        "wechat" | "weixin" | "微信" => Some("微信"),
        _ => None,
    };
    let needle = start_alias.unwrap_or(raw_needle.as_str());
    let wanted_browser = browser(&raw_needle);
    let mut best = None;
    let mut rank = 0;
    for app in apps {
        if app.id.is_empty() || app.id.contains(char::is_control) {
            continue;
        }
        if app.id.to_lowercase() == raw_needle || app.id.to_lowercase() == needle {
            return Ok(Some(&app.id));
        }
        if needle.contains('\\') {
            continue;
        }
        let name = app.name.to_lowercase();
        // "Copilot" can be both one variant's exact label and a family name.
        // Keep all its distinct IDs in contention for the bare request.
        let score = if (name == needle || name == raw_needle) && needle != "copilot" {
            2
        } else if start_alias == Some("微信") && (name == "wechat" || name == "weixin") {
            2
        } else if let Some(expected) = wanted_browser {
            // For example, neither Chrome Remote Desktop nor Copilot in Edge
            // is the browser itself.
            if browser(&name) != Some(expected) {
                continue;
            }
            1
        } else if name.contains(needle) && (needle == "copilot" || !name.contains("copilot")) {
            1
        } else {
            continue;
        };
        if score > rank {
            best = Some(app.id.as_str());
            rank = score;
        } else if score == rank && best != Some(&app.id) {
            best = None;
        }
    }
    if rank != 0 && best.is_none() {
        return Err(DesktopError::InvalidInput(format!(
            "Ambiguous Windows application {target:?}. Specify a unique name or AppID."
        )));
    }
    Ok(best)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{CoordinateMapper, LogicalPoint, MonitorInfo, Rect};

    #[test]
    fn physical_pixels_round_trip_through_virtual_desktop() {
        let origin = -2560;
        for extent in [1_u32, 1920, 2560 + 3840, 32769, 65535, 65536] {
            for offset in 0..extent {
                let axis = absolute(origin + offset as i32, origin, extent).unwrap();
                assert_eq!((axis as u32 * extent) >> 16, offset);
            }
            assert!(absolute(origin - 1, origin, extent).is_err());
            assert!(absolute(origin + extent as i32, origin, extent).is_err());
        }
        assert!(absolute(0, 0, 0).is_err());
        assert!(absolute(0, 0, 65537).is_err());
    }

    #[test]
    fn mixed_dpi_keeps_global_origin_and_fractional_local_scale() {
        let map = CoordinateMapper::new(vec![
            MonitorInfo {
                id: "main".into(),
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 3840,
                    height: 2160,
                },
                scale_factor: 1.5,
                primary: true,
                work_area: None,
            },
            MonitorInfo {
                id: "left".into(),
                bounds: Rect {
                    x: -1920,
                    y: -317,
                    width: 1920,
                    height: 1080,
                },
                scale_factor: 1.0,
                primary: false,
                work_area: None,
            },
        ])
        .unwrap();
        let desktop = map.bounds(None).unwrap();
        // #106: the last pixel of a monitor crop uses the same SendInput
        // coordinate as that pixel on the full desktop, even at a DPI seam.
        for (id, x, y, expected) in [
            ("main", 101., 153., (152, 230)),
            ("left", 101., 153., (-1819, -164)),
            ("left", 1919., 1079., (-1, 762)),
            ("main", 0., 0., (0, 0)),
            ("main", 3839. / 1.5, 2159. / 1.5, (3839, 2159)),
        ] {
            let local = LogicalPoint {
                monitor_id: id.into(),
                x,
                y,
            };
            for scope in [None, Some(id)] {
                let point = map.from_logical(scope, &local).unwrap();
                let (x, y) = map.to_physical(scope, point).unwrap();
                assert_eq!((x, y), expected);
                let decode = |v, start, size| {
                    start + ((absolute(v, start, size).unwrap() as u32 * size) >> 16) as i32
                };
                assert_eq!(
                    (
                        decode(x, desktop.x, desktop.width),
                        decode(y, desktop.y, desktop.height)
                    ),
                    expected
                );
            }
        }
    }

    #[test]
    fn symbols_honor_layout_modifiers_and_the_outer_chord() {
        let keys = |code| symbol_keys(code, |_| false).unwrap();
        assert_eq!(keys(0x0131), [0x10, 0x31]);
        assert_eq!(keys(0x0651), [0x11, 0xa5, 0x51]);
        assert_eq!(keys(0x0745), [0x11, 0xa5, 0x10, 0x45]);
        assert_eq!(
            symbol_keys(0x0751, |k| matches!(k, 0x10..=0x12)).unwrap(),
            [0x51]
        );
        assert!(symbol_keys(-1, |_| false).is_none());
        assert!(symbol_keys(0x0841, |_| false).is_none());
    }

    #[test]
    fn overlay_presses_match_once_out_of_order_and_evict_only_the_oldest() {
        use super::overlay_presses::{OverlayPress, record, take};
        use tokio::time::Instant;
        let mut queue = std::collections::VecDeque::new();
        let at = Instant::now();
        for time in 0..17 {
            record(
                &mut queue,
                OverlayPress {
                    window: 7,
                    time,
                    x: -10,
                    y: 20,
                    at,
                },
            );
        }
        assert_eq!(take(&mut queue, 7, 0, -10, 20), None);
        assert_eq!(take(&mut queue, 8, 1, -10, 20), None);
        assert_eq!(take(&mut queue, 7, 1, -9, 20), None);
        assert_eq!(take(&mut queue, 7, 1, -10, 19), None);
        assert_eq!(take(&mut queue, 7, 16, -10, 20), Some(at));
        assert_eq!(take(&mut queue, 7, 16, -10, 20), None);
        for time in 1..16 {
            assert_eq!(take(&mut queue, 7, time, -10, 20), Some(at));
        }
    }

    #[test]
    fn edit_style_distinguishes_a_zero_style_from_a_failed_query() {
        assert_eq!(edit_style_editable(0, 5), None);
        assert_eq!(edit_style_editable(0, 0), Some(true));
        assert_eq!(edit_style_editable(0x0800, 0), Some(false));
        assert_eq!(edit_style_editable(0x0004, 5), Some(true));
    }

    #[test]
    fn extended_navigation_and_editing_keys_are_distinct_from_keypad() {
        for vk in [
            0x21, 0x22, 0x23, 0x24, 0x25, 0x26, 0x27, 0x28, 0x2d, 0x2e, 0xa5,
        ] {
            assert!(is_extended_key(vk, 0x004d));
        }
        assert!(is_extended_key(0x5b, 0xe05b));
        assert!(!is_extended_key(0x66, 0x004d));
        assert!(!is_extended_key(0x0d, 0x001c));
    }

    #[test]
    fn app_target_accepts_one_literal_name_or_executable() {
        assert_eq!(
            app_target(r#" "Photo Viewer" "#).unwrap(),
            AppTarget::Name("Photo Viewer")
        );
        assert_eq!(
            app_target(r#""C:\Program Files\My App.EXE""#).unwrap(),
            AppTarget::Executable(r"C:\Program Files\My App.EXE")
        );
        assert_eq!(
            app_target("org.example!App").unwrap(),
            AppTarget::Name("org.example!App")
        );
        for invalid in [
            "",
            "-h",
            "notepad\0.exe",
            r#""calc.exe" -arg"#,
            "https://example.org",
            r"..\cmd.exe",
            r"\\host\app.exe",
            r"C:\test.cmd",
            r"C:\app.exe -arg",
            r"C:\app:other.exe",
        ] {
            assert!(app_target(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn path_order_precedes_app_paths_and_ignores_directories() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let dirs = [first.path().to_owned(), second.path().to_owned()];
        let app = second.path().join("Photo Editor.exe");
        std::fs::create_dir(first.path().join("Photo Editor.exe")).unwrap();
        std::fs::write(&app, []).unwrap();
        assert_eq!(
            executable("Photo Editor", &dirs, |_| panic!()),
            Some(app.clone())
        );
        assert_eq!(
            executable("Photo Editor.exe", &dirs, |_| panic!()),
            Some(app.clone())
        );
        let registered = executable("Viewer", &dirs, |exe| {
            assert_eq!(exe, "Viewer.exe");
            Some(app.clone())
        });
        assert_eq!(registered, Some(app));
    }

    #[test]
    fn start_apps_use_ids_and_unambiguous_names() {
        let apps: Vec<StartApp> = serde_json::from_str(r#"[{"Name":"Photo Editor","AppID":"One!App"},{"Name":"Photo","AppID":"Two!App"},{"Name":"Two!App","AppID":"Three!App"}]"#).unwrap();
        assert_eq!(start_app("two!app", &apps), Some("Two!App"));
        assert_eq!(start_app("photo", &apps), Some("Two!App"));
        assert_eq!(start_app("EDITOR", &apps), Some("One!App"));
        assert_eq!(start_app("pho", &apps), None);
        assert_eq!(start_app("missing", &apps), None);
    }

    #[test]
    fn chinese_and_english_app_aliases_resolve_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let edge_dir = dir.path().join("Microsoft").join("Edge").join("Application");
        std::fs::create_dir_all(&edge_dir).unwrap();
        let edge_exe = edge_dir.join("msedge.exe");
        std::fs::write(&edge_exe, []).unwrap();

        for alias in [
            "Edge",
            "Edge 浏览器",
            "Edge浏览器",
            "Microsoft Edge",
            "微软Edge",
            "微软浏览器",
        ] {
            assert_eq!(
                installed_browser(alias, [dir.path().to_path_buf()]),
                Some(edge_exe.clone()),
                "alias: {alias}"
            );
        }

        let sys_dir = tempfile::tempdir().unwrap();
        for bin in ["notepad.exe", "explorer.exe", "calc.exe", "wt.exe"] {
            std::fs::write(sys_dir.path().join(bin), []).unwrap();
        }
        let search = [sys_dir.path().to_path_buf()];
        assert_eq!(
            executable("记事本", &search, |_| None),
            Some(sys_dir.path().join("notepad.exe"))
        );
        assert_eq!(
            executable("资源管理器", &search, |_| None),
            Some(sys_dir.path().join("explorer.exe"))
        );
        assert_eq!(
            executable("计算器", &search, |_| None),
            Some(sys_dir.path().join("calc.exe"))
        );
        assert_eq!(
            executable("终端", &search, |_| None),
            Some(sys_dir.path().join("wt.exe"))
        );

        let apps: Vec<StartApp> = serde_json::from_str(
            r#"[
                {"Name":"Codex Dream Skin","AppID":"Auto.Codex"},
                {"Name":"Visual Studio Code","AppID":"Microsoft.VisualStudioCode"},
                {"Name":"Microsoft Edge","AppID":"MSEdge"},
                {"Name":"Google Chrome","AppID":"Chrome"},
                {"Name":"微信","AppID":"D:\\software\\Tencent\\Weixin\\Weixin.exe"},
                {"Name":"卸载微信","AppID":"D:\\software\\Tencent\\Weixin\\Uninstall.exe"}
            ]"#,
        )
        .unwrap();
        assert_eq!(
            start_app("VS Code", &apps),
            Some("Microsoft.VisualStudioCode")
        );
        assert_eq!(
            start_app("vscode", &apps),
            Some("Microsoft.VisualStudioCode")
        );
        assert_eq!(start_app("Edge 浏览器", &apps), Some("MSEdge"));
        assert_eq!(start_app("谷歌浏览器", &apps), Some("Chrome"));
        assert_eq!(
            start_app("微信", &apps),
            Some(r"D:\software\Tencent\Weixin\Weixin.exe")
        );
        assert_eq!(
            start_app("WeChat", &apps),
            Some(r"D:\software\Tencent\Weixin\Weixin.exe")
        );
    }
}
