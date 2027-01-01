//! `open "name"` app-name rules, pure and tested on any OS: normalizing the
//! name, the everyday names of built-in apps (English, Chinese, French), the
//! blocked-app check, and scoring Start Menu shortcut names.
//!
//! The Windows layer resolves the name to an executable or a shortcut and
//! starts it (`win::open_app`). Blocked apps are refused there both by the
//! requested name and by the resolved program's executable stem.

/// Names people and planners use for built-in apps, mapped to the process /
/// executable stem the client matches them by. Includes the blocked system
/// apps so `open "任务管理器"` or `open "Task Manager"` is refused like
/// `open "taskmgr"` rather than skipped past the block list.
const APP_ALIASES: &[(&str, &[&str])] = &[
    (
        "notepad",
        &["notepad", "note pad", "记事本", "記事本", "bloc-notes", "bloc notes"],
    ),
    (
        "calculatorapp",
        &[
            "calculator",
            "calc",
            "calculator app",
            "计算器",
            "計算機",
            "calculatrice",
        ],
    ),
    (
        "systemsettings",
        &[
            "settings",
            "setting",
            "windows settings",
            "设置",
            "设置应用",
            "系統設定",
            "系统设置",
            "paramètres",
            "parametres",
        ],
    ),
    (
        "explorer",
        &[
            "explorer",
            "file explorer",
            "windows explorer",
            "文件资源管理器",
            "档案资源管理器",
            "檔案總管",
            "资源管理器",
            "explorateur de fichiers",
            "explorateur",
        ],
    ),
    ("mspaint", &["paint", "mspaint", "paint app", "画图", "小画家", "小畫家"]),
    ("wordpad", &["wordpad", "write", "写字板", "寫字板"]),
    (
        "snippingtool",
        &[
            "snipping tool",
            "snip",
            "snippingtool",
            "截图工具",
            "剪取工具",
            "capture d'écran",
        ],
    ),
    (
        "cmd",
        &[
            "cmd",
            "command prompt",
            "command line",
            "命令提示符",
            "命令提示字元",
            "invite de commandes",
        ],
    ),
    (
        "powershell",
        &["powershell", "windows powershell", "pwsh"],
    ),
    (
        "windowsterminal",
        &[
            "terminal",
            "windows terminal",
            "wt",
            "终端",
            "終端機",
            "terminal windows",
        ],
    ),
    (
        "taskmgr",
        &[
            "task manager",
            "taskmgr",
            "任务管理器",
            "工作管理員",
            "gestionnaire des tâches",
        ],
    ),
    (
        "control",
        &["control panel", "control", "控制面板", "控制台", "panneau de configuration"],
    ),
    (
        "regedit",
        &["registry editor", "regedit", "注册表编辑器", "登錄編輯程式"],
    ),
    // Not a built-in: the everyday short name the planner writes for VS Code.
    ("code", &["vs code", "vscode"]),
];

/// Trim, collapse spaces, lowercase and drop a trailing `.exe` or `.lnk`:
/// what two names written differently compare as.
pub fn normalize(name: &str) -> String {
    let trimmed = name.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    let lowered = trimmed.to_lowercase();
    let collapsed = lowered.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = collapsed
        .strip_suffix(".exe")
        .or_else(|| collapsed.strip_suffix(".lnk"))
        .unwrap_or(&collapsed);
    stripped.trim().to_string()
}

/// The executable / process stem of a name or path (lowercase, no `.exe`).
pub fn stem_of(name: &str) -> String {
    let file = name.trim().rsplit(['\\', '/']).next().unwrap_or_default();
    let lower = file.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// The canonical stem of a built-in app's everyday name, else None.
pub fn known_stem(name: &str) -> Option<&'static str> {
    let n = normalize(name);
    if n.is_empty() {
        return None;
    }
    APP_ALIASES
        .iter()
        .find(|(_, names)| names.iter().any(|alias| normalize(alias) == n))
        .map(|(stem, _)| *stem)
}

/// Some(blocked stem) when `name` names a blocked app, directly (`taskmgr`,
/// `C:\Windows\System32\Taskmgr.exe`) or by an everyday name (`Task Manager`,
/// `任务管理器`), case-insensitively. None otherwise.
pub fn blocked_name(name: &str, blocked: &[String]) -> Option<String> {
    let asked = [known_stem(name).map(str::to_string), Some(stem_of(name))];
    let mut hit = None;
    for candidate in asked.into_iter().flatten() {
        if candidate.is_empty() {
            continue;
        }
        if blocked.iter().any(|b| stem_of(b) == candidate) {
            hit.get_or_insert(candidate);
        }
    }
    hit
}

/// How well a Start Menu shortcut name matches what was asked: 100 exact,
/// 85 one starts with the other on a word boundary, 70 the shortcut holds
/// the query as whole words, 55 the query is inside the shortcut name; else 0.
pub fn shortcut_score(query: &str, candidate: &str) -> u8 {
    let (q, c) = (normalize(query), normalize(candidate));
    if q.is_empty() || c.is_empty() {
        return 0;
    }
    if q == c {
        return 100;
    }
    let boundary = |long: &str, short: &str| long.starts_with(short) && long[short.len()..].starts_with(' ');
    if boundary(&c, &q) || boundary(&q, &c) {
        return 85;
    }
    let words = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
    let (qw, cw) = (words(&q), words(&c));
    let contains_words = |hay: &[String], needle: &[String]| {
        !needle.is_empty()
            && needle.len() <= hay.len()
            && hay.windows(needle.len()).any(|w| w == needle)
    };
    if contains_words(&cw, &qw) || contains_words(&qw, &cw) {
        return 70;
    }
    if q.chars().count() >= 3 && c.contains(&q) {
        return 55;
    }
    0
}

/// The best-scoring shortcut name for `query`, if any scores at all.
pub fn best_shortcut<'a>(query: &str, names: impl IntoIterator<Item = &'a str>) -> Option<(String, u8)> {
    names
        .into_iter()
        .map(|n| (n, shortcut_score(query, n)))
        .filter(|(_, score)| *score > 0)
        // Highest score; ties go to the shorter (usually the plain) name.
        .max_by(|(a, sa), (b, sb)| sa.cmp(sb).then_with(|| b.chars().count().cmp(&a.chars().count())))
        .map(|(n, score)| (n.to_string(), score))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_normalize_case_spaces_and_exe() {
        assert_eq!(normalize("  Notepad.EXE "), "notepad");
        assert_eq!(normalize("Google   Chrome"), "google chrome");
        assert_eq!(normalize("\"Visual Studio Code.lnk\""), "visual studio code");
        assert_eq!(normalize(""), "");
    }

    #[test]
    fn built_in_apps_are_known_by_their_everyday_names() {
        assert_eq!(known_stem("Notepad"), Some("notepad"));
        assert_eq!(known_stem("记事本"), Some("notepad"));
        assert_eq!(known_stem("计算器"), Some("calculatorapp"));
        assert_eq!(known_stem("Calculator"), Some("calculatorapp"));
        assert_eq!(known_stem("任务管理器"), Some("taskmgr"));
        assert_eq!(known_stem("Windows Terminal"), Some("windowsterminal"));
        assert_eq!(known_stem("wt.exe"), Some("windowsterminal"));
        assert_eq!(known_stem("VS Code"), Some("code"));
        assert_eq!(known_stem("Google Chrome"), None);
        assert_eq!(known_stem(""), None);
    }

    #[test]
    fn blocked_names_are_refused_by_stem_path_or_alias() {
        let blocked: Vec<String> = ["taskmgr", "SystemSettings", "cmd", "explorer", "windowsterminal"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(blocked_name("taskmgr", &blocked).as_deref(), Some("taskmgr"));
        assert_eq!(
            blocked_name(r"C:\Windows\System32\Taskmgr.exe", &blocked).as_deref(),
            Some("taskmgr")
        );
        assert_eq!(blocked_name("任务管理器", &blocked).as_deref(), Some("taskmgr"));
        assert_eq!(blocked_name("Task Manager", &blocked).as_deref(), Some("taskmgr"));
        assert_eq!(blocked_name("设置", &blocked).as_deref(), Some("systemsettings"));
        assert_eq!(blocked_name("终端", &blocked).as_deref(), Some("windowsterminal"));
        assert_eq!(blocked_name("notepad", &blocked), None);
        assert_eq!(blocked_name("notepad.exe", &blocked), None);
        assert_eq!(blocked_name("mytaskmgr", &blocked), None);
        assert_eq!(blocked_name("taskmgr", &[]), None);
    }

    #[test]
    fn shortcut_names_score_exact_then_prefix_then_words_then_substring() {
        assert_eq!(shortcut_score("Visual Studio Code", "Visual Studio Code"), 100);
        assert_eq!(shortcut_score("chrome", "Google Chrome"), 70);
        assert_eq!(shortcut_score("code", "Visual Studio Code"), 70, "a whole word");
        assert_eq!(shortcut_score("studio", "VisualStudio"), 55, "a substring of 3+ chars");
        assert_eq!(shortcut_score("Visual", "Visual Studio Code"), 85);
        assert_eq!(shortcut_score("Visual Studio", "Visual Studio Code"), 85);
        assert_eq!(shortcut_score("Studio", "Visual Studio Code"), 70);
        assert_eq!(shortcut_score("Google", "Google Chrome"), 85);
        assert_eq!(shortcut_score("wechat", "WeChat"), 100);
        assert_eq!(shortcut_score("x", "x"), 100);
        assert_eq!(shortcut_score("", "Anything"), 0);
        let names = ["Google Chrome", "Visual Studio Code", "WeChat"];
        assert_eq!(best_shortcut("Chrome", names), Some(("Google Chrome".into(), 70)));
        assert_eq!(best_shortcut("wechat", names), Some(("WeChat".into(), 100)));
        assert_eq!(best_shortcut("Nothing like it", names), None);
    }
}
