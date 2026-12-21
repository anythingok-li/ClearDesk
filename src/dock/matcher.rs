use std::collections::HashMap;

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;

use crate::config::DockPin;
use crate::tracker::RunningWindow;
use crate::util::normalize_path;
use crate::win32::{
    is_generic_shared_dir, resolve_effective_exe_with_origin, resolve_lnk_aumid, ResolvedExeOrigin,
};

#[derive(Debug, Clone)]
pub struct PinMatchInfo {
    pub effective_exe: String,
    pub exe_file_name: String,
    pub stem: String,
    pub app_dir: Option<String>,
    /// UWP / Store / PWA / Electron 应用的归一化 AppUserModelId（小写）
    pub aumid_lower: Option<String>,
    /// 仅当目标本身是 .exe 或 .lnk 直接指向 .exe 时为 true；脚本文本提取与非 .exe 目标为 false
    pub exact_target: bool,
}

#[derive(Debug, Clone)]
pub struct MatchedPinWindow {
    pub window: RunningWindow,
    /// true = 完整可执行文件路径精确匹配（可用于关闭窗口与强制结束进程）；
    /// false = 仅基于脚本同名或独占目录启动器推测（仅用于高亮与点击切换）
    pub exact: bool,
}

/// 清爽单图标突出放大判定（含 Y 轴校验）：仅当前鼠标位于有效纵向区间内命中的单个图标平滑放大至 max_scale
pub fn compute_single_hover_targets_2d(
    item_rects: &[D2D_RECT_F],
    mouse_in: bool,
    mouse_x: f32,
    mouse_y: f32,
    min_y: f32,
    max_y: f32,
    hit_pad: f32,
    max_scale: f32,
) -> (Option<usize>, Vec<f32>) {
    if !mouse_in || mouse_y < min_y || mouse_y > max_y {
        return (None, vec![1.0f32; item_rects.len()]);
    }
    compute_single_hover_targets(item_rects, mouse_in, mouse_x, hit_pad, max_scale)
}

/// 清爽单图标突出放大判定：仅当前鼠标命中的单个图标平滑放大至 max_scale，相邻图标严格保持 1.0 不跑位
pub fn compute_single_hover_targets(
    item_rects: &[D2D_RECT_F],
    mouse_in: bool,
    mouse_x: f32,
    hit_pad: f32,
    max_scale: f32,
) -> (Option<usize>, Vec<f32>) {
    let mut scales = vec![1.0f32; item_rects.len()];
    if !mouse_in || item_rects.is_empty() {
        return (None, scales);
    }
    let mut hovered = None;
    let mut best_dist = f32::MAX;
    for (i, r) in item_rects.iter().enumerate() {
        if mouse_x >= r.left - hit_pad && mouse_x <= r.right + hit_pad {
            let cx = (r.left + r.right) * 0.5;
            let dist = (mouse_x - cx).abs();
            if dist < best_dist {
                best_dist = dist;
                hovered = Some(i);
            }
        }
    }
    if let Some(hi) = hovered {
        scales[hi] = max_scale;
    }
    (hovered, scales)
}

pub fn compute_pin_match_info(pin: &DockPin) -> PinMatchInfo {
    let lower_target = pin.target.trim().to_ascii_lowercase();
    let is_shell_apps = lower_target.starts_with("shell:appsfolder\\");
    let resolved = resolve_effective_exe_with_origin(&pin.target);
    let (raw_resolved, exact_target) = if is_shell_apps {
        let exe_opt = pin
            .resolved_exe
            .as_deref()
            .filter(|c| !c.is_empty() && c.to_ascii_lowercase().ends_with(".exe"))
            .map(str::to_string);
        match exe_opt {
            Some(e) => (e, true),
            None => (pin.target.clone(), false),
        }
    } else {
        match resolved {
            Some(info) if info.origin == ResolvedExeOrigin::DirectOrShortcut => (info.path, true),
            Some(info) if info.origin == ResolvedExeOrigin::ScriptHeuristic => (info.path, false),
            Some(info) => {
                // 若 .lnk 失效但配置曾缓存过 .exe，仅用于非精确展示，严禁赋予 exact_target
                let fallback = if lower_target.ends_with(".lnk") {
                    pin.resolved_exe
                        .as_deref()
                        .filter(|c| !c.is_empty() && c.to_ascii_lowercase().ends_with(".exe"))
                        .map(str::to_string)
                } else {
                    None
                };
                (fallback.unwrap_or(info.path), false)
            }
            None => (pin.target.clone(), false),
        }
    };

    let effective_exe = normalize_path(&raw_resolved);
    let exe_file_name = std::path::Path::new(&effective_exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let stem = std::path::Path::new(&effective_exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let app_dir = std::path::Path::new(&effective_exe)
        .parent()
        .and_then(|p| p.to_str())
        .map(normalize_path)
        .filter(|d| !is_generic_shared_dir(d));

    let aumid_lower = {
        let lower_t = pin.target.trim().to_ascii_lowercase();
        if let Some(rest) = lower_t.strip_prefix("shell:appsfolder\\") {
            let trimmed = rest.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        } else {
            resolve_lnk_aumid(&pin.target).map(|a| a.to_ascii_lowercase())
        }
    };

    PinMatchInfo {
        effective_exe,
        exe_file_name,
        stem,
        app_dir,
        aumid_lower,
        exact_target,
    }
}

fn window_exe_stem(exe_key: &str) -> &str {
    std::path::Path::new(exe_key)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
}

fn window_exe_dir(exe_key: &str) -> Option<String> {
    std::path::Path::new(exe_key)
        .parent()
        .and_then(|p| p.to_str())
        .map(normalize_path)
}

fn is_generic_stem(stem: &str) -> bool {
    stem.len() < 3
        || matches!(
            stem,
            "app" | "run" | "start" | "main" | "launch" | "launcher" | "update"
        )
}

fn is_launcher_script_file(file_name_lower: &str) -> bool {
    matches!(
        std::path::Path::new(file_name_lower)
            .extension()
            .and_then(|e| e.to_str()),
        Some("cmd" | "bat" | "ps1" | "vbs" | "wsf")
    )
}

/// 两轮严格优先级匹配：
/// 第 1 轮：全体固定项先完成完整路径匹配（仅当 `exact_target == true` 即直接 .exe 或 .lnk -> .exe 时标记 `exact = true`；
///          脚本内容启发式提取出的 .exe 仍可高亮/切换，但 `exact = false` 禁入关闭/强杀名单）
/// 第 2 轮：仅针对尚未认领的窗口，允许脚本包装器按主名或独占安装目录启动器合并（`exact = false`，仅展示/切换，禁入关闭/强杀名单）
pub fn match_pinned_windows(
    pin_infos: &[PinMatchInfo],
    running: &[RunningWindow],
) -> (Vec<Vec<MatchedPinWindow>>, Vec<bool>) {
    let mut matched_per_pin: Vec<Vec<MatchedPinWindow>> = vec![Vec::new(); pin_infos.len()];
    let mut used = vec![false; running.len()];

    let mut dir_counts: HashMap<&str, usize> = HashMap::new();
    for info in pin_infos {
        if let Some(d) = info.app_dir.as_deref() {
            *dir_counts.entry(d).or_insert(0) += 1;
        }
    }

    // 第 0 轮：UWP / PWA / Electron 等带显式 AppUserModelId 精确匹配
    for (pi, info) in pin_infos.iter().enumerate() {
        let Some(pin_aumid) = info.aumid_lower.as_deref() else {
            continue;
        };
        for (wi, rw) in running.iter().enumerate() {
            if used[wi] {
                continue;
            }
            if rw
                .aumid
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(pin_aumid))
            {
                matched_per_pin[pi].push(MatchedPinWindow {
                    window: rw.clone(),
                    exact: true,
                });
                used[wi] = true;
            }
        }
    }

    // 第 1 轮：完整可执行文件路径精确匹配
    for (pi, info) in pin_infos.iter().enumerate() {
        if info.effective_exe.is_empty() {
            continue;
        }
        for (wi, rw) in running.iter().enumerate() {
            if used[wi] {
                continue;
            }
            if rw.exe_key == info.effective_exe {
                matched_per_pin[pi].push(MatchedPinWindow {
                    window: rw.clone(),
                    exact: info.exact_target,
                });
                used[wi] = true;
            }
        }
    }

    // 第 2 轮：脚本包装器与启动器（含 Squirrel/Electron `Update.exe` -> `app-*\*.exe` 子目录）匹配
    for (pi, info) in pin_infos.iter().enumerate() {
        let is_script = is_launcher_script_file(&info.exe_file_name);
        let is_launcher = info.exe_file_name.ends_with(".exe")
            && (info.exe_file_name.contains("launcher")
                || info.exe_file_name.contains("update")
                || info.exe_file_name.contains("bootstrap"));
        if !is_script && !is_launcher {
            continue;
        }
        let unique_dir = info
            .app_dir
            .as_deref()
            .filter(|d| dir_counts.get(d).copied().unwrap_or(0) == 1);

        for (wi, rw) in running.iter().enumerate() {
            if used[wi] {
                continue;
            }
            let stem_match = is_script
                && !is_generic_stem(&info.stem)
                && window_exe_stem(&rw.exe_key) == info.stem;
            let rw_dir = window_exe_dir(&rw.exe_key);
            let same_app_dir = (is_script || is_launcher)
                && unique_dir.is_some()
                && rw_dir.as_deref() == unique_dir;
            let squirrel_child_dir = is_launcher
                && unique_dir.is_some_and(|ud| {
                    let prefix = format!("{}\\app-", ud.trim_end_matches('\\'));
                    rw_dir.as_deref().is_some_and(|d| d.starts_with(&prefix))
                });

            if stem_match || same_app_dir || squirrel_child_dir {
                matched_per_pin[pi].push(MatchedPinWindow {
                    window: rw.clone(),
                    exact: false,
                });
                used[wi] = true;
            }
        }
    }

    let _ = HWND::default();
    (matched_per_pin, used)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::reorder_vec_item;

    #[test]
    fn reorder_vec_item_moves_forward_and_backward() {
        let mut v = vec!["a", "b", "c", "d"];
        assert!(reorder_vec_item(&mut v, 0, 2));
        assert_eq!(v, vec!["b", "c", "a", "d"]);
        assert!(reorder_vec_item(&mut v, 3, 1));
        assert_eq!(v, vec!["b", "d", "c", "a"]);
        assert!(!reorder_vec_item(&mut v, 2, 2));
        assert!(!reorder_vec_item(&mut v, 4, 0));
    }

    fn mk_pin_info(path: &str, app_dir: Option<&str>, exact_target: bool) -> PinMatchInfo {
        let effective_exe = normalize_path(path);
        let exe_file_name = std::path::Path::new(&effective_exe)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let stem = std::path::Path::new(&effective_exe)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        PinMatchInfo {
            effective_exe,
            exe_file_name,
            stem,
            app_dir: app_dir.map(normalize_path),
            aumid_lower: None,
            exact_target,
        }
    }

    #[test]
    fn dock_merges_script_and_launcher_windows_without_false_matches() {
        let mk_rw = |exe: &str| RunningWindow {
            hwnd: HWND::default(),
            title: "t".to_string(),
            exe_path: Some(exe.to_string()),
            exe_key: normalize_path(exe),
            aumid: None,
            is_minimized: false,
            is_foreground: false,
        };
        let pin_infos = vec![
            mk_pin_info(
                r"C:\Users\demo\AppData\Local\SampleProxy\SampleApp.cmd",
                Some(r"C:\Users\demo\AppData\Local\SampleProxy"),
                false,
            ),
            mk_pin_info(
                r"C:\Program Files\PDFgear\PDFLauncher.exe",
                Some(r"C:\Program Files\PDFgear"),
                true,
            ),
            mk_pin_info(r"C:\Windows\System32\cmd.exe", None, true),
        ];
        let running = vec![
            mk_rw(r"C:\Users\demo\AppData\Local\Programs\SampleApp\SampleApp.exe"),
            mk_rw(r"C:\Program Files\PDFgear\PDFgear.exe"),
            mk_rw(r"C:\Windows\System32\notepad.exe"),
        ];
        let (matched, used) = match_pinned_windows(&pin_infos, &running);
        assert_eq!(matched[0].len(), 1);
        assert!(!matched[0][0].exact);
        assert_eq!(matched[1].len(), 1);
        assert!(!matched[1][0].exact);
        assert_eq!(matched[2].len(), 0);
        assert_eq!(used, vec![true, true, false]);
    }

    #[test]
    fn fuzzy_script_and_updater_matches_are_never_marked_exact() {
        let mk_rw = |exe: &str| RunningWindow {
            hwnd: HWND::default(),
            title: "t".to_string(),
            exe_path: Some(exe.to_string()),
            exe_key: normalize_path(exe),
            aumid: None,
            is_minimized: false,
            is_foreground: false,
        };
        let pin_infos = vec![
            mk_pin_info(r"D:\Scripts\MyTool.cmd", Some(r"D:\Scripts"), false),
            mk_pin_info(r"D:\Vendor\Suite\Updater.exe", Some(r"D:\Vendor\Suite"), true),
            mk_pin_info(r"D:\Real\ExactApp.exe", Some(r"D:\Real"), true),
            mk_pin_info(r"D:\Real\HeuristicOnly.exe", Some(r"D:\Real"), false),
        ];
        let running = vec![
            mk_rw(r"E:\Other\MyTool.exe"),
            mk_rw(r"D:\Vendor\Suite\Unrelated.exe"),
            mk_rw(r"D:\Real\ExactApp.exe"),
            mk_rw(r"D:\Real\HeuristicOnly.exe"),
        ];
        let (matched, _) = match_pinned_windows(&pin_infos, &running);
        assert_eq!(matched[0].len(), 1);
        assert!(!matched[0][0].exact);
        assert_eq!(matched[1].len(), 1);
        assert!(!matched[1][0].exact);
        assert_eq!(matched[2].len(), 1);
        assert!(matched[2][0].exact);
        assert_eq!(matched[3].len(), 1);
        assert!(!matched[3][0].exact);
    }

    #[test]
    fn same_exe_name_in_different_dirs_are_isolated_per_pin() {
        let mk_rw = |exe: &str| RunningWindow {
            hwnd: HWND::default(),
            title: exe.to_string(),
            exe_path: Some(exe.to_string()),
            exe_key: normalize_path(exe),
            aumid: None,
            is_minimized: false,
            is_foreground: false,
        };
        let pin_infos = vec![
            mk_pin_info(r"D:\Tools\V1\studio.exe", Some(r"D:\Tools\V1"), true),
            mk_pin_info(r"E:\Tools\V2\studio.exe", Some(r"E:\Tools\V2"), true),
        ];
        let running = vec![
            mk_rw(r"D:\Tools\V1\studio.exe"),
            mk_rw(r"E:\Tools\V2\studio.exe"),
            mk_rw(r"F:\Other\studio.exe"),
        ];
        let (matched, used) = match_pinned_windows(&pin_infos, &running);
        assert_eq!(matched[0].len(), 1);
        assert!(matched[0][0].exact);
        assert_eq!(
            matched[0][0].window.exe_key,
            normalize_path(r"D:\Tools\V1\studio.exe")
        );
        assert_eq!(matched[1].len(), 1);
        assert!(matched[1][0].exact);
        assert_eq!(
            matched[1][0].window.exe_key,
            normalize_path(r"E:\Tools\V2\studio.exe")
        );
        assert_eq!(used, vec![true, true, false]);
    }

    #[test]
    fn dock_does_not_match_plain_documents_or_folders_as_scripts() {
        let mk_rw = |exe: &str| RunningWindow {
            hwnd: HWND::default(),
            title: exe.to_string(),
            exe_path: Some(exe.to_string()),
            exe_key: normalize_path(exe),
            aumid: None,
            is_minimized: false,
            is_foreground: false,
        };
        let pin_infos = vec![
            mk_pin_info(r"D:\Notes\studio.txt", Some(r"D:\Notes"), false),
            mk_pin_info(r"D:\Tools\App\launcher.txt", Some(r"D:\Tools\App"), false),
            mk_pin_info(r"D:\Work\studio", Some(r"D:\Work"), false),
        ];
        let running = vec![
            mk_rw(r"C:\Apps\studio.exe"),
            mk_rw(r"D:\Tools\App\helper.exe"),
        ];
        let (matched, used) = match_pinned_windows(&pin_infos, &running);
        assert!(matched[0].is_empty());
        assert!(matched[1].is_empty());
        assert!(matched[2].is_empty());
        assert_eq!(used, vec![false, false]);
    }

    #[test]
    fn single_icon_hover_scales_only_hovered_item_keeping_neighbors_stable() {
        let slots = vec![
            D2D_RECT_F {
                left: 20.0,
                top: 16.0,
                right: 64.0,
                bottom: 60.0,
            },
            D2D_RECT_F {
                left: 74.0,
                top: 16.0,
                right: 118.0,
                bottom: 60.0,
            },
            D2D_RECT_F {
                left: 128.0,
                top: 16.0,
                right: 172.0,
                bottom: 60.0,
            },
        ];

        let (hovered, scales) = compute_single_hover_targets(&slots, true, 96.0, 5.0, 1.24);
        assert_eq!(hovered, Some(1));
        assert_eq!(scales, vec![1.0, 1.24, 1.0]);

        let (hovered_out, scales_out) =
            compute_single_hover_targets(&slots, false, 96.0, 5.0, 1.24);
        assert_eq!(hovered_out, None);
        assert_eq!(scales_out, vec![1.0, 1.0, 1.0]);

        // 2D 悬停判定：鼠标在透明溢出区域（mouse_y < min_y）不得触发放大
        let (hovered_above, scales_above) =
            compute_single_hover_targets_2d(&slots, true, 96.0, 4.0, 14.0, 62.0, 5.0, 1.24);
        assert_eq!(hovered_above, None);
        assert_eq!(scales_above, vec![1.0, 1.0, 1.0]);
        let (hovered_inside, scales_inside) =
            compute_single_hover_targets_2d(&slots, true, 96.0, 36.0, 14.0, 62.0, 5.0, 1.24);
        assert_eq!(hovered_inside, Some(1));
        assert_eq!(scales_inside, vec![1.0, 1.24, 1.0]);
    }

    #[test]
    fn dock_matches_uwp_by_aumid_and_squirrel_child_app_dir() {
        let uwp_pin = PinMatchInfo {
            effective_exe: normalize_path("shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            exe_file_name: String::new(),
            stem: String::new(),
            app_dir: None,
            aumid_lower: Some("microsoft.windowscalculator_8wekyb3d8bbwe!app".to_string()),
            exact_target: false,
        };
        let squirrel_pin = PinMatchInfo {
            effective_exe: normalize_path(r"C:\Users\demo\AppData\Local\Discord\Update.exe"),
            exe_file_name: "update.exe".to_string(),
            stem: "update".to_string(),
            app_dir: Some(normalize_path(r"C:\Users\demo\AppData\Local\Discord")),
            aumid_lower: None,
            exact_target: true,
        };
        let running = vec![
            RunningWindow {
                hwnd: HWND(0x11 as *mut std::ffi::c_void),
                title: "计算器".to_string(),
                exe_path: Some(r"C:\Program Files\WindowsApps\Calc\CalculatorApp.exe".to_string()),
                exe_key: "aumid:microsoft.windowscalculator_8wekyb3d8bbwe!app".to_string(),
                aumid: Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".to_string()),
                is_minimized: false,
                is_foreground: false,
            },
            RunningWindow {
                hwnd: HWND(0x22 as *mut std::ffi::c_void),
                title: "Discord".to_string(),
                exe_path: Some(r"C:\Users\demo\AppData\Local\Discord\app-1.0.9163\Discord.exe".to_string()),
                exe_key: normalize_path(r"C:\Users\demo\AppData\Local\Discord\app-1.0.9163\Discord.exe"),
                aumid: None,
                is_minimized: false,
                is_foreground: false,
            },
        ];

        let (matched, used) = match_pinned_windows(&[uwp_pin, squirrel_pin], &running);
        assert_eq!(matched[0].len(), 1);
        assert!(matched[0][0].exact, "UWP AUMID 匹配应视为精确匹配");
        assert_eq!(matched[1].len(), 1);
        assert!(
            matched[1][0].window.title == "Discord",
            "Squirrel Update.exe 应匹配到同目录 app-* 子目录中的真实进程"
        );
        assert_eq!(used, vec![true, true]);
    }
}
