include!("util_shared.rs");

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

pub const PRODUCT_DIR: &str = "ClaudeWindowsCN";
pub const EXE_NAME: &str = "claude-windows-cn.exe";
const HELPER_FLAG: &str = "--run-assistant-helper";

/// Where the assistant keeps its data: next to the program for a portable copy,
/// otherwise the per-user directory.
pub fn data_dir() -> Result<PathBuf, String> {
    match portable_data_dir() {
        Some(dir) => Ok(dir),
        None => legacy_data_dir(),
    }
}

/// The per-user directory, which every copy used before portable data existed.
pub fn legacy_data_dir() -> Result<PathBuf, String> {
    Ok(local_app_data()?.join(PRODUCT_DIR))
}

/// A portable copy keeps its data in `data` beside the program once its own
/// install.json says it is portable; a fresh download uses the per-user
/// directory until installed in place. Once its install.json decides, the
/// answer holds for the process, and a location where no file can be created,
/// such as read-only media, falls back to the per-user directory.
fn portable_data_dir() -> Option<PathBuf> {
    static DECIDED: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    if let Some(decided) = DECIDED.get() {
        return decided.clone();
    }
    let root = env::current_exe().ok()?.parent()?.to_path_buf();
    let portable = portable_install(&root)?;
    let decided = portable.then(|| root.join("data")).filter(|data| {
        // An existing directory can still refuse new files, so try one.
        let probe = data.join(format!(".write-test-{}", std::process::id()));
        let writable = fs::create_dir_all(data)
            .and_then(|()| fs::write(&probe, b""))
            .is_ok();
        let _ = fs::remove_file(&probe);
        writable
    });
    DECIDED.get_or_init(|| decided).clone()
}

/// Whether the install.json in `root` belongs to this assistant and says
/// portable; `None` while there is no readable install.json to decide by.
fn portable_install(root: &Path) -> Option<bool> {
    let raw = fs::read_to_string(root.join("install.json")).ok()?;
    let value =
        serde_json::from_str::<serde_json::Value>(raw.trim_start_matches('\u{feff}')).ok()?;
    let field = |name: &str| value.get(name).and_then(serde_json::Value::as_str);
    Some(field("product") == Some("claude-windows-cn") && field("mode") == Some("portable"))
}

pub fn local_app_data() -> Result<PathBuf, String> {
    env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "无法读取当前用户 LocalAppData 目录。".to_string())
}

pub fn ps_quote(value: impl AsRef<str>) -> String {
    format!("'{}'", value.as_ref().replace('\'', "''"))
}

pub fn ps_path(path: &Path) -> String {
    ps_quote(path.to_string_lossy())
}

fn powershell_command() -> Command {
    let mut command = Command::new("powershell.exe");
    // PowerShell 7's module paths can make Windows PowerShell load incompatible
    // built-in modules. Let Windows PowerShell rebuild its own default paths.
    command.env_remove("PSModulePath");
    hide_window(&mut command);
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
    ]);
    command
}

pub fn powershell(script: &str) -> Result<String, String> {
    let script = format!(
        // Older .NET defaults Windows PowerShell 5.1 to SSL3/TLS 1.0, which GitHub rejects.
        // Add TLS 1.2 only then; SystemDefault (0) already lets the OS negotiate.
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false; if ([int][Net.ServicePointManager]::SecurityProtocol -ne 0) {{ [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 3072 }}; {script}"
    );
    let output = powershell_command()
        .args(["-Command", &script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("PowerShell 启动失败：{error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else if stderr.is_empty() {
        Err(format!(
            "PowerShell 退出码 {:?}：{stdout}",
            output.status.code()
        ))
    } else {
        Err(stderr)
    }
}

pub fn caller_identity() -> Result<(String, u32), String> {
    let identity = powershell(
        "[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; (Get-Process -Id $PID).SessionId",
    )?;
    let mut lines = identity.lines();
    let sid = lines.next().ok_or("无法读取原调用用户 SID。")?.trim();
    let session: u32 = lines
        .next()
        .ok_or("无法读取原调用会话。")?
        .trim()
        .parse()
        .map_err(|_| "原调用会话无效。")?;
    if !sid.starts_with("S-1-") {
        return Err("原调用用户 SID 无效。".into());
    }
    Ok((sid.to_string(), session))
}

pub fn download(url: &str, destination: &Path) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("下载地址必须使用 HTTPS。".to_string());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建下载目录失败：{error}"))?;
    }
    let script = format!(
        "$ProgressPreference='SilentlyContinue'; Invoke-WebRequest -Uri {} -OutFile {} -UseBasicParsing; if ((Get-Item -LiteralPath {}).Length -eq 0) {{ throw '下载文件为空。' }}",
        ps_quote(url), ps_path(destination), ps_path(destination),
    );
    powershell(&script).map(|_| ())
}

pub fn hide_window(command: &mut Command) {
    #[cfg(windows)]
    command.creation_flags(0x08000000);
}

pub fn write_script(path: &Path, content: &str) -> Result<(), String> {
    let mut bytes = vec![0xef, 0xbb, 0xbf];
    bytes.extend_from_slice(content.as_bytes());
    fs::write(path, bytes).map_err(|error| format!("写入 {} 失败：{error}", path.display()))
}

pub fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<(), String> {
    fs::create_dir_all(path.parent().ok_or("记录目录无效。")?)
        .map_err(|error| error.to_string())?;
    let stage = path.with_extension("json.tmp");
    fs::write(
        &stage,
        serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?,
    )
    .map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
    replace_file(&stage, path)
}

pub fn run_script(script: &Path) -> Result<String, String> {
    let output = powershell_command()
        .arg("-File")
        .arg(script)
        .output()
        .map_err(|error| format!("启动脚本失败：{error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(format!("{stdout}\n{stderr}").trim().to_string())
    } else {
        Err(format!(
            "脚本退出码 {:?}\n{stdout}\n{stderr}",
            output.status.code()
        ))
    }
}

pub fn run_elevated_script(script: &Path, work_dir: &Path) -> Result<String, String> {
    let (completion, live_log) = launch_elevated(script, work_dir)?;
    wait_for_helper(&completion, &live_log, |_| {})
}

pub fn run_elevated_script_with_logs(
    script: &Path,
    work_dir: &Path,
    on_log: impl FnMut(&str),
) -> Result<String, String> {
    // Launch failures never reach the log, so only the helper's own result is shortened.
    let (completion, live_log) = launch_elevated(script, work_dir)?;
    wait_for_helper(&completion, &live_log, on_log).map_err(|error| without_streamed_log(&error))
}

/// The caller already received the whole log, so repeating it in the error would
/// make one run look like several.
fn without_streamed_log(error: &str) -> String {
    match error.split_once('\n') {
        Some((summary, _)) => format!("{}，详细原因见执行日志", summary.trim_end()),
        None => error.into(),
    }
}

fn launch_elevated(script: &Path, work_dir: &Path) -> Result<(PathBuf, PathBuf), String> {
    let completion = work_dir.join("helper-result.json");
    let live_log = work_dir.join("helper-live.log");
    if completion.exists() {
        fs::remove_file(&completion).map_err(|error| error.to_string())?;
    }
    if live_log.exists() {
        fs::remove_file(&live_log).map_err(|error| error.to_string())?;
    }
    let exe = env::current_exe().map_err(|error| error.to_string())?;
    let args = format!(
        "{HELPER_FLAG} \"{}\" \"{}\"",
        script.display(),
        completion.display()
    );
    let launch = format!(
        "Start-Process -FilePath {} -ArgumentList {} -WorkingDirectory {} -Verb RunAs -WindowStyle Hidden | Out-Null",
        ps_path(&exe), ps_quote(args), ps_path(work_dir)
    );
    powershell(&launch).map_err(|error| format!("管理员操作未启动（可能取消了 UAC）：{error}"))?;
    Ok((completion, live_log))
}

fn wait_for_helper(
    completion: &Path,
    live_log: &Path,
    mut on_log: impl FnMut(&str),
) -> Result<String, String> {
    let start = Instant::now();
    let mut last_log_bytes = 0usize;
    while start.elapsed() < Duration::from_secs(20 * 60) {
        // Check first: the log is complete once the result exists, so the read below
        // cannot miss lines written between the two.
        let completed = completion.exists();
        if let Ok(bytes) = fs::read(live_log) {
            if bytes.len() > last_log_bytes {
                let chunk = String::from_utf8_lossy(&bytes[last_log_bytes..]);
                on_log(&chunk);
                last_log_bytes = bytes.len();
            }
        }
        if completed {
            let raw = fs::read_to_string(completion).map_err(|error| error.to_string())?;
            let result: HelperResult = serde_json::from_str(&raw)
                .map_err(|error| format!("管理员操作结果无效：{error}"))?;
            return if result.ok {
                Ok(result.log)
            } else {
                Err(result.log)
            };
        }
        thread::sleep(Duration::from_millis(500));
    }
    Err("管理员操作等待超时，请检查 UAC 和操作日志。".to_string())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct HelperResult {
    ok: bool,
    log: String,
}

pub fn run_helper_if_requested() -> bool {
    let mut args = env::args_os();
    let _ = args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new(HELPER_FLAG)) {
        return false;
    }
    let Some(script) = args.next().map(PathBuf::from) else {
        std::process::exit(2);
    };
    let Some(result_path) = args.next().map(PathBuf::from) else {
        std::process::exit(2);
    };
    let live_log = result_path.with_file_name("helper-live.log");
    let result = match run_script_to_log(&script, &live_log) {
        Ok(log) => HelperResult { ok: true, log },
        Err(log) => HelperResult { ok: false, log },
    };
    let code = if result.ok { 0 } else { 1 };
    if let Ok(bytes) = serde_json::to_vec(&result) {
        let _ = fs::write(result_path, bytes);
    }
    std::process::exit(code);
}

fn run_script_to_log(script: &Path, log_path: &Path) -> Result<String, String> {
    let file = fs::File::create(log_path).map_err(|error| error.to_string())?;
    let stderr = file.try_clone().map_err(|error| error.to_string())?;
    let status = powershell_command()
        .arg("-File")
        .arg(script)
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(stderr))
        .status()
        .map_err(|error| format!("启动管理员脚本失败：{error}"))?;
    let log = String::from_utf8_lossy(&fs::read(log_path).unwrap_or_default()).to_string();
    if status.success() {
        Ok(log)
    } else {
        Err(format!("管理员脚本退出码 {:?}\n{log}", status.code()))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn only_this_assistant_s_portable_install_json_selects_portable_data() {
        let root = env::temp_dir().join(format!(
            "claude-portable-manifest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        // Undecided until an install.json exists, e.g. a fresh download.
        assert_eq!(portable_install(&root), None);
        let manifest = root.join("install.json");
        for (content, expected) in [
            (
                r#"{"product":"claude-windows-cn","mode":"portable"}"#,
                Some(true),
            ),
            (
                "\u{feff}{\"product\":\"claude-windows-cn\",\"mode\":\"portable\"}",
                Some(true),
            ),
            (
                r#"{"product":"claude-windows-cn","mode":"user"}"#,
                Some(false),
            ),
            (
                r#"{"product":"another-tool","mode":"portable"}"#,
                Some(false),
            ),
            ("not json", None),
        ] {
            fs::write(&manifest, content).unwrap();
            assert_eq!(portable_install(&root), expected, "{content}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn streamed_failure_logs_are_reported_once() {
        let root = env::temp_dir().join(format!("claude-helper-log-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let completion = root.join("helper-result.json");
        let live_log = root.join("helper-live.log");
        let log = "[2/7] 查找 Claude Desktop\r\n[错误] 未找到可用的前端资源\r\n";
        let result = HelperResult {
            ok: false,
            log: format!("管理员脚本退出码 Some(1)\n{log}"),
        };
        fs::write(&live_log, log).unwrap();
        fs::write(&completion, serde_json::to_vec(&result).unwrap()).unwrap();
        let mut streamed = String::new();
        let error =
            wait_for_helper(&completion, &live_log, |chunk| streamed.push_str(chunk)).unwrap_err();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(streamed, log);
        // Callers without a live log still need the full output.
        assert_eq!(error, result.log);
        assert_eq!(
            without_streamed_log(&error),
            "管理员脚本退出码 Some(1)，详细原因见执行日志"
        );
        assert_eq!(without_streamed_log("等待超时"), "等待超时");
    }

    #[test]
    fn windows_powershell_launchers_load_native_security_module() {
        let root = env::temp_dir().join(format!(
            "claude-windows-cn-powershell-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let script = "$ErrorActionPreference='Stop'; (Get-AuthenticodeSignature -FilePath (Join-Path $PSHOME 'powershell.exe')).Status.ToString()";
        let script_path = root.join("security.ps1");
        write_script(&script_path, script).unwrap();
        let results = [
            powershell(script),
            run_script(&script_path),
            run_script_to_log(&script_path, &root.join("security.log")),
        ];
        let resolved = fs::canonicalize(&root).unwrap();
        assert!(resolved.starts_with(fs::canonicalize(env::temp_dir()).unwrap()));
        fs::remove_dir_all(resolved).unwrap();
        for result in results {
            assert_eq!(result.unwrap().trim(), "Valid");
        }
    }
}
