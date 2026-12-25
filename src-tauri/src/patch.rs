use crate::engine_cache::{self, download_engine};
use crate::{
    claude::{self, ClaudePackage},
    operation::{OperationOutcome, OperationState},
    util::{self, ps_path, ps_quote},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const ENGINE_URL: &str =
    "https://github.com/javaht/claude-desktop-zh-cn/archive/refs/heads/main.zip";
const ENGINE_DOWNLOAD_URL: &str =
    "https://codeload.github.com/javaht/claude-desktop-zh-cn/zip/refs/heads/main";
pub(crate) const ENGINE_DIR: &str = "patch-engine";
const WINDOWS_PATCH_IO_FUNCTIONS: &str = include_str!("windows_patch_io.ps1");
// The engine keeps the desktop pack named zh-CN but uses the shell's runtime locale
// for the frontend. Only fall back to the legacy name when the new entry is absent.
const FRONTEND_CATALOGS: [&str; 2] = ["zh-Hans.json", "zh-CN.json"];
// Additional loose files written by Install-LanguageFiles but omitted by
// upstream Remove-LanguageFiles. Packed installs restore the entire ASAR instead.
const LOOSE_HANS_FILES: [&str; 4] = [
    "ion-dist/i18n/zh-Hans.json",
    "ion-dist/i18n/statsig/zh-Hans.json",
    "ion-dist/i18n/dynamic/zh-Hans.json",
    "ion-dist/i18n/frame-shell/zh-Hans.json",
];

// Reused from claude-desktop-zh: retain its bundle batching and effort-label adaptation.
const FAST_HARDCODED_FRONTEND_PATCH_FUNCTION: &str = r#"
function Patch-HardcodedFrontendStrings {
    param(
        [string]$ResourcesPath,
        [string]$Language
    )

    $assetsDir = Join-Path $ResourcesPath "ion-dist\assets\v1"
    $jsFiles = @(Get-ChildItem (Join-Path $assetsDir "*.js") -ErrorAction SilentlyContinue)
    if ($jsFiles.Count -eq 0) {
        throw "未找到前端 JS bundle: $assetsDir"
    }

    $plainMap = @{}
    $plainSources = New-Object System.Collections.Generic.List[string]
    $rawPairs = New-Object System.Collections.Generic.List[object]
    foreach ($pair in @(Get-FrontendHardcodedReplacements $Language)) {
        $source = [string]$pair[0]
        $target = [string]$pair[1]
        if (Test-StructuralJsReplacement $source) {
            continue
        }
        if (Test-PlainUiTextReplacement $source) {
            if (-not $plainMap.ContainsKey($source)) {
                $plainMap[$source] = $target
                [void]$plainSources.Add($source)
            }
        } else {
            [void]$rawPairs.Add(@($source, $target))
        }
    }

    $plainRegex = $null
    if ($plainSources.Count -gt 0) {
        $escaped = foreach ($source in $plainSources) {
            [System.Text.RegularExpressions.Regex]::Escape($source)
        }
        $quoteClass = '["' + "'" + [char]96 + ']'
        $pattern = '(?<quote>' + $quoteClass + ')(?<source>' + ($escaped -join '|') + ')\k<quote>'
        $plainRegex = [System.Text.RegularExpressions.Regex]::new(
            $pattern,
            [System.Text.RegularExpressions.RegexOptions]::CultureInvariant
        )
    }

    $patchedFiles = 0
    $patchedStrings = 0
    $fileIndex = 0
    foreach ($file in $jsFiles) {
        $fileIndex += 1
        if (($fileIndex -eq 1) -or ($fileIndex % 50 -eq 0) -or ($fileIndex -eq $jsFiles.Count)) {
            Write-Host "  scanning frontend bundles: $fileIndex/$($jsFiles.Count)" -ForegroundColor DarkGray
        }

        $text = [System.IO.File]::ReadAllText($file.FullName, [System.Text.Encoding]::UTF8)
        $patched = $text
        $count = 0

        foreach ($pair in $rawPairs) {
            $source = [string]$pair[0]
            if (-not $patched.Contains($source)) {
                continue
            }
            $target = [string]$pair[1]
            $index = $patched.IndexOf($source, [System.StringComparison]::Ordinal)
            while ($index -ge 0) {
                $count += 1
                $index = $patched.IndexOf($source, $index + $source.Length, [System.StringComparison]::Ordinal)
            }
            $patched = $patched.Replace($source, $target)
        }

        if ($patched.Contains('"low","medium","high","xhigh","max"')) {
            $script:__effortLabelReplacementCount = 0
            $effortLabelPattern = '(?<prefix>label:)(?<item>[$A-Za-z_][$\w]*)\.name,value:\k<item>\.id,checked:(?<checked>[^,{}]+),onSelect:\(\)=>(?<select>[$A-Za-z_][$\w]*)\(\k<item>\.id,!1\)\}'
            $effortLabelRegex = [System.Text.RegularExpressions.Regex]::new(
                $effortLabelPattern,
                [System.Text.RegularExpressions.RegexOptions]::CultureInvariant
            )
            $patched = $effortLabelRegex.Replace($patched, {
                param($match)
                $script:__effortLabelReplacementCount += 1
                $item = $match.Groups["item"].Value
                $checked = $match.Groups["checked"].Value
                $select = $match.Groups["select"].Value
                return 'label:({low:"低",medium:"中",high:"高",xhigh:"超高",max:"最高"}[' + $item + '.id]??' + $item + '.name),value:' + $item + '.id,checked:' + $checked + ',onSelect:()=>'+ $select + '(' + $item + '.id,!1)}'
            })
            $count += $script:__effortLabelReplacementCount
            $script:__effortLabelReplacementCount = 0
        }

        if ($plainRegex) {
            $script:__frontendReplacementCount = 0
            $patched = $plainRegex.Replace($patched, {
                param($match)
                $source = $match.Groups["source"].Value
                $target = $plainMap[$source]
                if ($null -eq $target) {
                    return $match.Value
                }
                $script:__frontendReplacementCount += 1
                $quote = $match.Groups["quote"].Value
                return $quote + $target + $quote
            })
            $count += $script:__frontendReplacementCount
            $script:__frontendReplacementCount = 0
        }

        if ($patched -ne $text) {
            Backup-ModifiedFile $ResourcesPath $file.FullName
            [System.IO.File]::WriteAllText($file.FullName, $patched, $Utf8NoBom)
            $patchedFiles += 1
            $patchedStrings += $count
        }
    }

    Write-Host "  patched hardcoded frontend strings: $patchedStrings replacements in $patchedFiles files" -ForegroundColor Green
}
"#;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupFile {
    relative_path: String,
    sha256: String,
    size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BackupManifest {
    package_full_name: String,
    version: String,
    install_location: String,
    backup_set: String,
    files: Vec<BackupFile>,
    applied_mode: Option<String>,
    engine_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingPatch {
    package_full_name: String,
    version: String,
    install_location: String,
    engine_sha256: String,
}

pub struct PatchState {
    pub applied_mode: Option<String>,
    pub backup_ready: bool,
    pub external_localization: bool,
    pub recovery_required: bool,
    /// Mode recorded for an older Claude version that an official update replaced.
    pub previous_mode: Option<String>,
    pub validation_error: Option<String>,
}

fn manifest_path() -> Result<PathBuf, String> {
    Ok(util::data_dir()?.join("patch-backup.json"))
}

fn pending_path() -> Result<PathBuf, String> {
    Ok(util::data_dir()?.join("patch-pending.json"))
}

pub fn recovery_message(package: &ClaudePackage) -> Result<String, String> {
    let root = read_pending()?
        .map(|pending| PathBuf::from(pending.install_location))
        .unwrap_or_else(|| package.root());
    Ok(format!(
        "上次汉化未完成，需人工核查。记录：{}；备份：{}。请保留日志和备份，不要删除整个助手数据目录。",
        pending_path()?.display(),
        root.join("app/resources/.zh-cn-backups").display()
    ))
}

fn read_pending() -> Result<Option<PendingPatch>, String> {
    let path = pending_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let raw =
        fs::read_to_string(path).map_err(|error| format!("读取未完成汉化记录失败：{error}"))?;
    serde_json::from_str(&raw)
        .map(Some)
        .map_err(|error| format!("未完成汉化记录无效，需人工核查：{error}"))
}

fn clear_pending() -> Result<(), String> {
    fs::remove_file(pending_path()?).map_err(|error| format!("清除未完成汉化记录失败：{error}"))
}

fn read_manifest() -> Result<Option<BackupManifest>, String> {
    let path = manifest_path()?;
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|error| format!("读取补丁备份记录失败：{error}"))?;
    let manifest =
        serde_json::from_str(&raw).map_err(|error| format!("补丁备份记录无效：{error}"))?;
    Ok(Some(manifest))
}

fn save_manifest(manifest: &BackupManifest) -> Result<(), String> {
    util::write_json(&manifest_path()?, manifest)
        .map_err(|error| format!("保存备份记录失败：{error}"))
}

pub fn state(package: &ClaudePackage) -> Result<PatchState, String> {
    Ok(state_with_records(
        package,
        read_manifest()?,
        read_pending()?,
    ))
}

fn state_with_records(
    package: &ClaudePackage,
    manifest: Option<BackupManifest>,
    pending: Option<PendingPatch>,
) -> PatchState {
    let recovery_required = pending.is_some();
    let pending_for_current = pending.as_ref().is_some_and(|item| {
        item.package_full_name == package.package_full_name
            && item.version == package.version
            && item.install_location == package.install_location
    });
    let external_assets = has_localization_assets(&package.resources());
    let Some(manifest) = manifest else {
        return PatchState {
            applied_mode: None,
            backup_ready: false,
            external_localization: external_assets && !pending_for_current,
            recovery_required,
            previous_mode: None,
            validation_error: None,
        };
    };
    if manifest.package_full_name != package.package_full_name
        || manifest.version != package.version
        || manifest.install_location != package.install_location
    {
        return PatchState {
            applied_mode: None,
            backup_ready: false,
            external_localization: external_assets && !pending_for_current,
            recovery_required,
            previous_mode: manifest.applied_mode,
            validation_error: None,
        };
    }
    let valid = validate_backup(&manifest, package).is_ok();
    // Damaged resources must not hide an otherwise usable restore operation.
    let (localized, validation_error) = match has_simplified_chinese(&package.resources()) {
        Ok(localized) => (localized, None),
        Err(error) => (false, Some(error)),
    };
    PatchState {
        applied_mode: if localized && !recovery_required {
            manifest.applied_mode
        } else {
            None
        },
        backup_ready: valid,
        external_localization: external_assets && !valid && !pending_for_current,
        recovery_required,
        previous_mode: None,
        validation_error,
    }
}

fn has_simplified_chinese(resources: &Path) -> Result<bool, String> {
    let archive = resources.join("ion-dist.asar");
    // Match the engine's layout priority; a leftover workspace must not mask a bad ASAR.
    let catalog = if archive.try_exists().map_err(|error| error.to_string())? {
        read_asar_chinese_catalog(&archive)
            .map_err(|error| format!("校验 ion-dist.asar 内简体中文资源失败：{error}"))?
    } else {
        let i18n = resources.join("ion-dist/i18n");
        let mut catalog = None;
        for name in FRONTEND_CATALOGS {
            match fs::read(i18n.join(name)) {
                Ok(bytes) => {
                    catalog = Some(bytes);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("读取简体中文资源失败：{error}")),
            }
        }
        catalog
    };
    let Some(catalog) = catalog else {
        return Ok(false);
    };
    let catalog = catalog.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&catalog);
    let translations: std::collections::HashMap<String, String> =
        serde_json::from_slice(catalog)
            .map_err(|error| format!("简体中文词库不是有效的 JSON 词表：{error}"))?;
    if translations.is_empty() {
        return Err("简体中文词库为空。".into());
    }
    Ok(true)
}

fn read_asar_chinese_catalog(archive: &Path) -> Result<Option<Vec<u8>>, String> {
    let mut file = fs::File::open(archive).map_err(|error| error.to_string())?;
    let file_size = file.metadata().map_err(|error| error.to_string())?.len();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .map_err(|error| error.to_string())?;
    let word = |offset| u32::from_le_bytes(prefix[offset..offset + 4].try_into().unwrap()) as u64;
    let (header_size, payload_size, json_size) = (word(4), word(8), word(12));
    // Bound allocations and validate both Chromium Pickles before trusting offsets.
    if word(0) != 4
        || !(8..=64 * 1024 * 1024).contains(&header_size)
        || payload_size + 4 != header_size
        || (json_size + 7) & !3 != payload_size
        || 8 + header_size > file_size
    {
        return Err("ASAR 头部长度或格式无效。".into());
    }
    let mut header = vec![0; json_size as usize];
    file.read_exact(&mut header)
        .map_err(|error| error.to_string())?;
    let header: serde_json::Value =
        serde_json::from_slice(&header).map_err(|error| error.to_string())?;
    if !header["files"].is_object() {
        return Err("ASAR 缺少文件索引。".into());
    }
    let files = &header["files"]["i18n"]["files"];
    let Some(entry) = FRONTEND_CATALOGS.iter().find_map(|name| files.get(*name)) else {
        return Ok(None);
    };
    if entry.get("link").is_some()
        || entry.get("files").is_some()
        || entry["unpacked"].as_bool() == Some(true)
    {
        return Err("简体中文词库不是 ASAR 内的普通文件。".into());
    }
    let size = entry["size"].as_u64().ok_or("词库大小无效。")?;
    let offset = entry["offset"]
        .as_str()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or("词库偏移无效。")?;
    let start = (8 + header_size)
        .checked_add(offset)
        .ok_or("词库偏移越界。")?;
    if !(1..=32 * 1024 * 1024).contains(&size)
        || start.checked_add(size).is_none_or(|end| end > file_size)
    {
        return Err("词库大小或偏移越界。".into());
    }
    file.seek(SeekFrom::Start(start))
        .map_err(|error| error.to_string())?;
    let mut catalog = vec![0; size as usize];
    file.read_exact(&mut catalog)
        .map_err(|error| error.to_string())?;
    if let Some(integrity) = entry.get("integrity") {
        let hash = format!("{:x}", Sha256::digest(&catalog));
        if integrity["algorithm"].as_str() != Some("SHA256")
            || !integrity["hash"]
                .as_str()
                .is_some_and(|expected| expected.eq_ignore_ascii_case(&hash))
        {
            return Err("简体中文词库 SHA256 校验失败。".into());
        }
    }
    Ok(Some(catalog))
}

fn loose_hans_asset(resources: &Path) -> Option<PathBuf> {
    if resources.join("ion-dist.asar").exists() {
        return None;
    }
    LOOSE_HANS_FILES
        .iter()
        .map(|path| resources.join(path))
        .find(|path| path.exists())
}

fn has_localization_assets(resources: &Path) -> bool {
    if resources.join(".zh-cn-backups").exists() || loose_hans_asset(resources).is_some() {
        return true;
    }
    ["zh-CN", "zh-TW", "zh-HK"].iter().any(|language| {
        resources
            .join("ion-dist")
            .join("i18n")
            .join(format!("{language}.json"))
            .exists()
            || resources.join(format!("{language}.json")).exists()
    })
}

fn validate_backup(manifest: &BackupManifest, package: &ClaudePackage) -> Result<PathBuf, String> {
    if manifest.package_full_name != package.package_full_name
        || manifest.version != package.version
        || manifest.install_location != package.install_location
    {
        return Err("备份不属于当前 Claude Desktop 包和版本。".into());
    }
    let root = package.resources().join(".zh-cn-backups");
    let backup = PathBuf::from(&manifest.backup_set);
    if backup.parent() != Some(root.as_path()) || !backup.is_dir() || manifest.files.is_empty() {
        return Err("当前版本备份目录无效或没有备份文件。".into());
    }
    let actual = collect_backup_files(&backup)?;
    if actual.len() != manifest.files.len() {
        return Err("备份文件数量与记录不一致。".into());
    }
    for file in &manifest.files {
        validate_relative(&file.relative_path)?;
        let item = actual
            .iter()
            .find(|item| item.relative_path == file.relative_path)
            .ok_or_else(|| format!("备份缺少文件：{}", file.relative_path))?;
        if item.size != file.size || item.sha256 != file.sha256 {
            return Err(format!("备份文件摘要不匹配：{}", file.relative_path));
        }
    }
    Ok(backup)
}

fn validate_relative(relative: &str) -> Result<(), String> {
    let path = Path::new(relative);
    if path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("备份包含不安全路径：{relative}"));
    }
    Ok(())
}

fn collect_backup_files(root: &Path) -> Result<Vec<BackupFile>, String> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).map_err(|error| format!("读取备份目录失败：{error}"))?
        {
            let entry = entry.map_err(|error| error.to_string())?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
            if metadata.file_type().is_symlink() {
                return Err("备份目录包含符号链接。".into());
            }
            if metadata.is_dir() {
                stack.push(entry.path());
                continue;
            }
            if !metadata.is_file() {
                return Err("备份目录包含非常规文件。".into());
            }
            let relative = entry
                .path()
                .strip_prefix(root)
                .map_err(|error| error.to_string())?
                .to_string_lossy()
                .replace('/', "\\");
            validate_relative(&relative)?;
            files.push(BackupFile {
                relative_path: relative,
                sha256: util::sha256(&entry.path())?,
                size: metadata.len(),
            });
        }
    }
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(files)
}

struct Engine {
    work: PathBuf,
    root: PathBuf,
    script: PathBuf,
    sha256: String,
}

/// Startup cleanup of engine leftovers from earlier versions.
pub fn clean_cache(data: &Path) -> Vec<String> {
    let engine_dir = data.join(ENGINE_DIR);
    let mut errors = engine_cache::prune_unreferenced(data, &engine_dir.join("cache"));
    match pending_path() {
        Ok(pending) => errors.extend(engine_cache::prune_failed_runs(data, &engine_dir, &pending)),
        Err(error) => errors.push(error),
    }
    errors
}

/// Runs on every exit path after the engine was fetched, success or failure.
fn finish_engine_run(engine: &Engine, succeeded: bool, operation: &OperationState) {
    let errors = match (util::data_dir(), pending_path()) {
        (Ok(data), Ok(pending)) => engine_cache::finish_run(
            &data,
            &data.join(ENGINE_DIR),
            &pending,
            &engine.work,
            succeeded,
        ),
        (Err(error), _) | (_, Err(error)) => vec![error],
    };
    for error in errors {
        operation.log(error);
    }
}

fn fetch_engine(operation: &OperationState) -> Result<Engine, String> {
    operation.step("检查最新汉化引擎");
    let data = util::data_dir()?;
    let engine_dir = data.join(ENGINE_DIR);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_millis();
    let work = engine_dir.join(format!("run-{}-{time}", std::process::id()));
    fs::create_dir_all(&work).map_err(|error| error.to_string())?;
    let cache_dir = engine_dir.join("cache");
    let result = fetch_engine_into(&work, &cache_dir, time, operation);
    let errors = match &result {
        Ok(engine) => engine_cache::prune(&data, &cache_dir, &engine.sha256),
        // Nothing has run yet, so a failed download or check leaves no evidence worth keeping.
        Err(_) => util::remove_work_dir(&work).err().into_iter().collect(),
    };
    for error in errors {
        operation.log(error);
    }
    result
}

fn fetch_engine_into(
    work: &Path,
    cache_dir: &Path,
    time: u128,
    operation: &OperationState,
) -> Result<Engine, String> {
    let zip = work.join("main.zip");
    let cache = download_engine(ENGINE_DOWNLOAD_URL, cache_dir, &zip, operation)?;
    let sha256 = cache.sha256.clone();
    operation.log(format!(
        "引擎来源：{ENGINE_URL}；检查时间：{time}；SHA256：{sha256}"
    ));
    let extracted = work.join("extracted");
    util::powershell(&format!(
        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
        ps_path(&zip),
        ps_path(&extracted)
    ))?;
    let roots = fs::read_dir(&extracted)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    if roots.len() != 1 {
        return Err("最新引擎压缩包目录结构不符合预期。".into());
    }
    let root = roots[0].clone();
    let source = root.join("scripts").join("install_windows.ps1");
    let contents = fs::read_to_string(&source)
        .map_err(|error| format!("最新引擎缺少 Windows 脚本：{error}"))?;
    if !root.join("resources").join("frontend-zh-CN.json").is_file()
        || !contents.contains("function Find-ClaudePath")
        || !contents.contains("function Get-ClaudeResourcesPath")
        || !contents.contains("function Restore-LatestBackup")
        || !contents.contains("function Uninstall-WindowsLanguagePack")
    {
        return Err("最新引擎结构不兼容，已停止操作。".into());
    }
    // Publish only archives that passed extraction and the engine structure checks.
    fs::create_dir_all(cache_dir).map_err(|error| error.to_string())?;
    let archive_stage = cache_dir.join("archive.partial");
    fs::copy(&zip, &archive_stage).map_err(|error| error.to_string())?;
    util::replace_file(&archive_stage, &cache_dir.join(format!("{sha256}.zip")))?;
    let metadata_stage = cache_dir.join("metadata.partial");
    fs::write(
        &metadata_stage,
        serde_json::to_vec(&cache).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    util::replace_file(&metadata_stage, &cache_dir.join("metadata.json"))?;
    Ok(Engine {
        work: work.to_path_buf(),
        root,
        script: source,
        sha256,
    })
}

pub fn apply(mode: &str, operation: &OperationState) -> Result<OperationOutcome, String> {
    if mode != "safe" {
        return Err("仅支持 Cowork 兼容汉化。".into());
    }
    let package = claude::query_package()?.ok_or("未安装官方 Claude Desktop。")?;
    if read_pending()?.is_some() {
        return Err(recovery_message(&package)?);
    }
    let existing = read_manifest()?.filter(|manifest| {
        manifest.package_full_name == package.package_full_name
            && manifest.version == package.version
            && manifest.install_location == package.install_location
    });
    if let Some(ref manifest) = existing {
        validate_backup(manifest, &package)?;
    }
    if existing.is_none() && has_localization_assets(&package.resources()) {
        return Err("检测到其他来源的中文资源或备份，助手不会接管。".into());
    }
    let engine = fetch_engine(operation)?;
    let result = apply_with_engine(mode, &package, existing, &engine, operation);
    finish_engine_run(&engine, result.is_ok(), operation);
    result
}

fn apply_with_engine(
    mode: &str,
    package: &ClaudePackage,
    existing: Option<BackupManifest>,
    engine: &Engine,
    operation: &OperationState,
) -> Result<OperationOutcome, String> {
    let script = adapt_engine(engine, package)?;
    apply_transaction(
        mode,
        package,
        existing,
        engine,
        operation,
        |action, pending| run_engine(engine, &script, package, action, pending, operation),
    )
}

fn apply_transaction(
    mode: &str,
    package: &ClaudePackage,
    existing: Option<BackupManifest>,
    engine: &Engine,
    operation: &OperationState,
    mut run: impl FnMut(&str, Option<&PendingPatch>) -> Result<String, String>,
) -> Result<OperationOutcome, String> {
    let backup_root = package.resources().join(".zh-cn-backups");
    let pending = PendingPatch {
        package_full_name: package.package_full_name.clone(),
        version: package.version.clone(),
        install_location: package.install_location.clone(),
        engine_sha256: engine.sha256.clone(),
    };
    let result = (|| {
        if let Some(mut manifest) = existing.clone() {
            operation.step("按当前版本备份恢复原始文件");
            // Reapply can already mutate files during its initial restore.
            run("uninstall", Some(&pending))?;
            verify_restored(&manifest, package)?;
            manifest.applied_mode = None;
            save_manifest(&manifest)?;
        }
        operation.step("应用简体中文资源");
        run("install", existing.is_none().then_some(&pending))?;
        let set = unique_backup_set(&backup_root)?;
        let files = collect_backup_files(&set)?;
        if files.is_empty() {
            return Err("补丁操作完成，但没有可验证的原始文件备份。".into());
        }
        if !has_simplified_chinese(&package.resources())? {
            return Err("脚本退出成功，但未找到简体中文资源。".into());
        }
        let manifest = BackupManifest {
            package_full_name: package.package_full_name.clone(),
            version: package.version.clone(),
            install_location: package.install_location.clone(),
            backup_set: set.display().to_string(),
            files,
            applied_mode: Some(mode.into()),
            engine_sha256: engine.sha256.clone(),
        };
        save_manifest(&manifest)?;
        clear_pending()?;
        Ok(OperationOutcome::done("简体中文已应用。"))
    })();
    match result {
        Err(error) => {
            operation.log(format!("汉化失败：{error}"));
            // The elevated wrapper records the transaction immediately before engine writes.
            // UAC / preflight failures, and engine failures proven to have left every app
            // file untouched, have no transaction to roll back.
            if read_pending()?.is_none() {
                return Err(error);
            }
            match rollback_apply(
                &pending,
                existing.as_ref(),
                package,
                engine,
                operation,
                &mut run,
            ) {
                Ok(()) => Err(format!("{error}；操作失败但已验证回滚。")),
                Err(rollback_error) => Err(format!(
                    "{error}；无法证明安全恢复：{rollback_error}。{}",
                    recovery_message(package)?
                )),
            }
        }
        result => result,
    }
}

fn unique_backup_set(root: &Path) -> Result<PathBuf, String> {
    let root_metadata =
        fs::symlink_metadata(root).map_err(|error| format!("读取当前版本备份失败：{error}"))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("当前版本备份根目录无效。".into());
    }
    let entries = fs::read_dir(root)
        .map_err(|error| format!("读取当前版本备份失败：{error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取当前版本备份失败：{error}"))?;
    if entries.len() != 1 {
        return Err("当前版本备份目录数量不符合预期。".into());
    }
    let entry = &entries[0];
    let metadata = fs::symlink_metadata(entry.path()).map_err(|error| error.to_string())?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("当前版本备份不是常规目录。".into());
    }
    Ok(entry.path())
}

fn rollback_apply(
    pending: &PendingPatch,
    existing: Option<&BackupManifest>,
    package: &ClaudePackage,
    engine: &Engine,
    operation: &OperationState,
    run: &mut impl FnMut(&str, Option<&PendingPatch>) -> Result<String, String>,
) -> Result<(), String> {
    if pending.package_full_name != package.package_full_name
        || pending.version != package.version
        || pending.install_location != package.install_location
        || pending.engine_sha256 != engine.sha256
    {
        return Err("未完成记录与当前包或引擎不一致".into());
    }
    let set = unique_backup_set(&package.resources().join(".zh-cn-backups"))?;
    let files = collect_backup_files(&set)?;
    if files.is_empty() {
        return Err("本次备份为空".into());
    }
    // Reapply may add backups for newly patched files, but must preserve all recorded originals.
    if let Some(existing) = existing {
        for original in &existing.files {
            if !files.iter().any(|file| {
                file.relative_path == original.relative_path
                    && file.sha256 == original.sha256
                    && file.size == original.size
            }) {
                return Err(format!("原始备份已变化：{}", original.relative_path));
            }
        }
    }
    let mut manifest = BackupManifest {
        package_full_name: package.package_full_name.clone(),
        version: package.version.clone(),
        install_location: package.install_location.clone(),
        backup_set: set.display().to_string(),
        files,
        applied_mode: None,
        engine_sha256: engine.sha256.clone(),
    };
    validate_backup(&manifest, package)?;
    operation.step("汉化失败，恢复当前版本原始文件");
    run("uninstall", None)?;
    verify_restored(&manifest, package)?;
    manifest.applied_mode = None;
    save_manifest(&manifest)?;
    clear_pending()?;
    Ok(())
}

pub fn restore(operation: &OperationState) -> Result<OperationOutcome, String> {
    let package = claude::query_package()?.ok_or("未安装官方 Claude Desktop。")?;
    if read_pending()?.is_some() {
        return Err(recovery_message(&package)?);
    }
    let mut manifest = read_manifest()?.ok_or("没有本助手创建的当前版本备份，无法恢复。")?;
    validate_backup(&manifest, &package)?;
    let engine = fetch_engine(operation)?;
    let result = (|| {
        let script = adapt_engine(&engine, &package)?;
        operation.step("恢复当前 Claude 版本的原始文件");
        run_engine(&engine, &script, &package, "uninstall", None, operation)?;
        verify_restored(&manifest, &package)?;
        manifest.applied_mode = None;
        manifest.engine_sha256 = engine.sha256.clone();
        save_manifest(&manifest)?;
        Ok(OperationOutcome::done("当前 Claude 版本的原始文件已恢复。"))
    })();
    finish_engine_run(&engine, result.is_ok(), operation);
    result
}

fn verify_restored(manifest: &BackupManifest, package: &ClaudePackage) -> Result<(), String> {
    for file in &manifest.files {
        let target = backup_target(&package, &file.relative_path)?;
        if !target.is_file() || util::sha256(&target)? != file.sha256 {
            return Err(format!("恢复后文件校验失败：{}", file.relative_path));
        }
    }
    let resources = package.resources();
    let remaining = [
        "ion-dist/i18n/zh-CN.json",
        "zh-CN.json",
        "ion-dist/i18n/statsig/zh-CN.json",
    ]
    .iter()
    .map(|path| resources.join(path))
    .find(|path| path.exists())
    .or_else(|| loose_hans_asset(&resources));
    if let Some(path) = remaining {
        return Err(format!("恢复后仍存在简体中文资源：{}", path.display()));
    }
    Ok(())
}

fn backup_target(package: &ClaudePackage, relative: &str) -> Result<PathBuf, String> {
    validate_relative(relative)?;
    if let Some(rest) = relative.strip_prefix("_app\\") {
        validate_relative(rest)?;
        Ok(package.root().join("app").join(rest))
    } else {
        Ok(package.resources().join(relative))
    }
}

fn replace_function(source: &str, name: &str, replacement: &str) -> Result<String, String> {
    let marker = format!("function {name}");
    let start = source
        .match_indices(&marker)
        .find(|(index, _)| {
            source[index + marker.len()..]
                .chars()
                .next()
                .is_some_and(|next| next.is_whitespace() || matches!(next, '{' | '('))
        })
        .map(|(index, _)| index)
        .ok_or_else(|| format!("最新引擎缺少 {name}。"))?;
    let body = source[start..]
        .find('{')
        .map(|index| start + index)
        .ok_or_else(|| format!("{name} 结构无效。"))?;
    let mut depth = 0i32;
    for (offset, character) in source[body..].char_indices() {
        if character == '{' {
            depth += 1;
        }
        if character == '}' {
            depth -= 1;
            if depth == 0 {
                let end = body + offset + 1;
                return Ok(format!(
                    "{}{}\n{}",
                    &source[..start],
                    replacement,
                    &source[end..]
                ));
            }
        }
    }
    Err(format!("最新引擎 {name} 括号不匹配。"))
}

fn adapt_write_access(source: &str) -> Result<String, String> {
    if source.contains("function Assert-WriteAccess {") {
        if !source.contains("function Test-WriteAccess {") {
            return Err("最新引擎缺少 Test-WriteAccess。".into());
        }
        // The wrapper owns ACL changes. Keep the engine's boolean probes and
        // Assert-WriteAccess failure path, including its optional-path handling.
        return replace_function(
            source,
            "Grant-WriteAccess",
            r#"function Grant-WriteAccess {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return $true }
    return (Test-WriteAccess $Path)
}"#,
        );
    }
    let acl_call = "Enable-WriteAccess $resourcesPath";
    if source.matches(acl_call).count() != 1 {
        return Err("最新引擎的写权限调用结构已变化。".into());
    }
    Ok(source.replace(
        acl_call,
        "Write-Host '跳过引擎内部 ACL 更新；外层已授予原调用用户写权限。'",
    ))
}

fn adapt_cowork_backup(source: &str) -> Result<String, String> {
    if !source.contains("Patch-CoworkService") {
        return Ok(source.to_owned());
    }
    let backup = r#"$backupDir = Join-Path $backupRoot "init-backup""#;
    if source.matches(backup).count() != 1 || !source.contains("function New-BackupSet {") {
        return Err("最新引擎的 Cowork 备份结构已变化。".into());
    }
    // The service must join the same verified backup set as the frontend and Claude.exe.
    // A second set would prevent both recording success and restoring the original files.
    Ok(source.replace(backup, "$backupDir = New-BackupSet $ResourcesPath"))
}

fn adapt_engine(engine: &Engine, package: &ClaudePackage) -> Result<PathBuf, String> {
    let source = fs::read_to_string(&engine.script).map_err(|error| error.to_string())?;
    // write_script adds one UTF-8 BOM; retaining the source BOM breaks PowerShell param().
    let mut content = source.trim_start_matches('\u{feff}').to_owned();
    let marker = "$script:DetectedUnpackagedClaudePaths = @(Get-UnpackagedClaudePaths)";
    if !content.contains(marker) {
        return Err("最新引擎的 Claude 目标选择结构已变化。".into());
    }
    content = content.replace(marker, "$script:DetectedUnpackagedClaudePaths = @()");
    content = adapt_write_access(&content)?;
    content = adapt_cowork_backup(&content)?;
    content = replace_function(
        &content,
        "Patch-HardcodedFrontendStrings",
        FAST_HARDCODED_FRONTEND_PATCH_FUNCTION,
    )?;
    let (sid, session) = util::caller_identity()?;
    content = replace_function(
        &content,
        "Stop-ClaudeProcesses",
        &format!(
            "function Stop-ClaudeProcesses {{\n{}\n}}",
            claude::close_desktop_script(package, &sid, session)
        ),
    )?;
    let find = format!(
        "function Find-ClaudePath {{ return {} }}",
        ps_quote(&package.install_location)
    );
    content = replace_function(&content, "Find-ClaudePath", &find)?;
    let config = format!(
        r#"function Get-ClaudeConfigPaths {{
        $roaming = {roaming}; $local = {local}; $family = {family}
        return @(
            (Join-Path $roaming 'Claude\config.json'),
            (Join-Path $local ('Packages\' + $family + '\LocalCache\Roaming\Claude\config.json'))
        )
    }}"#,
        roaming = ps_quote(env::var("APPDATA").map_err(|_| "无法读取当前用户 AppData。")?),
        local = ps_quote(env::var("LOCALAPPDATA").map_err(|_| "无法读取当前用户 LocalAppData。")?),
        family = ps_quote(&package.package_family_name),
    );
    content = replace_function(&content, "Get-ClaudeConfigPaths", &config)?;
    let process = format!(
        r#"function Test-ClaudeDesktopProcessPath {{
        param([string]$Path)
        return ($Path -and $Path.StartsWith({prefix}, [System.StringComparison]::OrdinalIgnoreCase))
    }}"#,
        prefix = ps_quote(format!("{}\\app\\", package.install_location))
    );
    content = replace_function(&content, "Test-ClaudeDesktopProcessPath", &process)?;
    // New engines removed Frida resident mode entirely; older engines must still disable it.
    let legacy_frida = "Disable-FridaResidentForDiskInstall";
    if content.contains(legacy_frida) {
        content = replace_function(
            &content,
            legacy_frida,
            &format!("function {legacy_frida} {{ }}"),
        )?;
    }
    for name in [
        "Remove-LegacyAppxForkArtifacts",
        "Repair-ClaudeDesktopShortcut",
        "Start-CoworkVMService",
    ] {
        content = replace_function(&content, name, &format!("function {name} {{ }}"))?;
    }
    content = replace_function(
        &content,
        "Restart-Claude",
        "function Restart-Claude { param([string]$ClaudePath) }",
    )?;
    content = replace_function(
        &content,
        "Invoke-PreInstallCleanup",
        "function Invoke-PreInstallCleanup { }",
    )?;
    let backup_guard = r#"function Restore-LatestBackup {
        param([string]$ResourcesPath)
        $root=Join-Path $ResourcesPath '.zh-cn-backups'
        $sets=@(Get-ChildItem -LiteralPath $root -Directory -ErrorAction Stop)
        if ($sets.Count -ne 1) { throw '当前版本备份目录无效。' }
        $backup=$sets[0].FullName
        $files=@(Get-ChildItem -LiteralPath $backup -File -Recurse -ErrorAction Stop)
        if ($files.Count -eq 0) { throw '当前版本备份为空。' }
        foreach ($file in $files) {
            $relative=$file.FullName.Substring($backup.Length).TrimStart('\','/')
            if ($relative -match '(^|[\\/])\.\.([\\/]|$)') { throw '备份包含不安全路径。' }
            if ($relative.StartsWith('_app\',[System.StringComparison]::OrdinalIgnoreCase)) {
                $target=Join-Path (Split-Path -Parent $ResourcesPath) $relative.Substring(5)
            } else { $target=Join-Path $ResourcesPath $relative }
            New-Item -ItemType Directory -Path (Split-Path -Parent $target) -Force | Out-Null
            Invoke-AssistantFileRetry -Path $target -Action {
                Copy-Item -LiteralPath $file.FullName -Destination $target -Force -ErrorAction Stop
            }
        }
    }"#;
    if content.contains("Sync-ClaudeExeAsarIntegrity") {
        content = replace_function(&content, "Sync-ClaudeExeAsarIntegrity", "")?;
    }
    content = replace_function(
        &content,
        "Restore-LatestBackup",
        &format!("{WINDOWS_PATCH_IO_FUNCTIONS}\n{backup_guard}"),
    )?;
    let uninstall_write_check = if content.contains("function Assert-WriteAccess {") {
        "Assert-WriteAccess $resourcesPath '恢复'"
    } else {
        ""
    };
    let hans_files = LOOSE_HANS_FILES.map(ps_quote).join(", ");
    let uninstall = format!(
        r#"function Uninstall-WindowsLanguagePack {{
        $paths=Get-ClaudeResourcesPath; $resourcesPath=$paths['Resources']
        Stop-ClaudeProcesses
        {uninstall_write_check}
        Restore-LatestBackup $resourcesPath
        # The desktop pack identifies a localized loose installation. Never clean
        # an unrelated workspace alongside an ASAR or an already restored app.
        if ((Test-Path -LiteralPath (Join-Path $resourcesPath 'zh-CN.json') -PathType Leaf) -and
            -not (Test-Path -LiteralPath (Join-Path $resourcesPath 'ion-dist.asar'))) {{
            foreach ($relative in @({hans_files})) {{
                $file = Join-Path $resourcesPath $relative
                if (Test-Path -LiteralPath $file -PathType Leaf) {{
                    Remove-Item -LiteralPath $file -Force -ErrorAction Stop
                }}
            }}
        }}
        Remove-LanguageFiles $resourcesPath
        # Restored bundles already contain the original language lists; do not rewrite them.
        Set-ClaudeLocale 'en-US'
    }}"#
    );
    content = replace_function(&content, "Uninstall-WindowsLanguagePack", &uninstall)?;
    let adapted = engine
        .root
        .join("scripts")
        .join("install_windows_assistant.ps1");
    util::write_script(&adapted, &content)?;
    let syntax = format!("$tokens=$null; $errors=$null; [System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$tokens, [ref]$errors) | Out-Null; if ($errors.Count -gt 0) {{ throw ($errors | ForEach-Object {{ $_.Message }} | Out-String) }}", ps_path(&adapted));
    util::powershell(&syntax).map_err(|error| format!("适配后的汉化脚本语法错误：{error}"))?;
    Ok(adapted)
}

// Called only when the same package's service was running before this operation.
pub(crate) const RESTORE_COWORK_SERVICE_FUNCTION: &str = r#"
function Restore-AssistantCoworkService {
    param([string]$ExpectedPath)
    $service=Get-CimInstance Win32_Service -Filter "Name='CoworkVMService'" -ErrorAction Stop
    if (-not $service -or $service.PathName.Trim().Trim('"') -ne $ExpectedPath) { throw 'Cowork 服务归属已变化，无法恢复。' }
    if ($service.State -eq 'Running') { return }
    Start-Service -Name CoworkVMService -ErrorAction Stop
    $deadline=[DateTime]::UtcNow.AddSeconds(15)
    do {
        $service=Get-CimInstance Win32_Service -Filter "Name='CoworkVMService'" -ErrorAction Stop
        if ($service -and $service.State -eq 'Running') { Write-Output '已恢复 CoworkVMService'; return }
        Start-Sleep -Milliseconds 250
    } while ([DateTime]::UtcNow -lt $deadline)
    throw '恢复 CoworkVMService 运行状态超时。'
}
"#;

// The engine can fail before it creates a backup, e.g. on an unsupported frontend layout.
// A missing backup alone proves nothing, so compare every app path and its content instead.
const APP_SNAPSHOT_FUNCTION: &str = r#"
function Get-AssistantAppSnapshot {
    param([string]$Root)
    $entries=foreach ($item in @(Get-ChildItem -LiteralPath $Root -Recurse -Force -ErrorAction Stop)) {
        if ($item.PSIsContainer) { $item.FullName; continue }
        $hash=(Get-FileHash -LiteralPath $item.FullName -Algorithm SHA256 -ErrorAction Stop).Hash
        "$($item.FullName)|$($item.Length)|$hash"
    }
    return (@($entries | Sort-Object) -join "`n")
}
"#;

fn run_engine(
    engine: &Engine,
    script: &Path,
    package: &ClaudePackage,
    action: &str,
    pending: Option<&PendingPatch>,
    operation: &OperationState,
) -> Result<String, String> {
    let work = engine.root.parent().ok_or("引擎工作目录无效。")?;
    let wrapper = work.join(format!("run-{action}.ps1"));
    let record_path = pending_path()?;
    let script_content = engine_wrapper(
        script,
        package,
        action,
        pending.map(|p| (p, record_path.as_path())),
    )?;
    util::write_script(&wrapper, &script_content)?;
    util::run_elevated_script_with_logs(&wrapper, work, |chunk| operation.log(chunk))
}

fn engine_mode_argument(script: &Path) -> Result<String, String> {
    // Read declared parameters without executing the engine or touching Claude.
    let supports_mode = util::powershell(&format!(
        "(Get-Command -Name {} -CommandType ExternalScript -ErrorAction Stop).Parameters.ContainsKey('PatchMode')",
        ps_path(script)
    ))?;
    match supports_mode.as_str() {
        "True" => Ok("-PatchMode 'safe'".into()),
        "False" => Ok(String::new()),
        _ => Err("无法确认最新汉化引擎支持的模式。".into()),
    }
}

fn engine_wrapper(
    script: &Path,
    package: &ClaudePackage,
    action: &str,
    pending: Option<(&PendingPatch, &Path)>,
) -> Result<String, String> {
    let mode_argument = engine_mode_argument(script)?;
    let caller_sid =
        util::powershell("[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value")?;
    if caller_sid.is_empty() {
        return Err("无法确认原调用用户 SID。".into());
    }
    let (record_pending, clear_unchanged) = if let Some((pending, path)) = pending {
        // Use the original user's absolute path even when UAC uses another account.
        // CreateNew refuses to overwrite another unfinished transaction.
        let record = format!(
            r#"
            {APP_SNAPSHOT_FUNCTION}
            try {{ $before=Get-AssistantAppSnapshot $app }} catch {{ Write-Output "无法记录汉化前的文件状态：$_" }}
            $record=[System.IO.File]::Open({path}, [System.IO.FileMode]::CreateNew, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
            $recorded=$true
            try {{
                $bytes=[System.Text.Encoding]::UTF8.GetBytes({json})
                $record.Write($bytes, 0, $bytes.Length)
            }} finally {{ $record.Dispose() }}
        "#,
            path = ps_path(path),
            json = ps_quote(serde_json::to_string(pending).map_err(|e| e.to_string())?)
        );
        // Only drop the record this run created, and only with proof that nothing changed.
        // Any difference or unreadable file keeps it for rollback or manual review.
        let clear = format!(
            r#"
            if ($recorded -and $before) {{
                try {{
                    if ((Get-AssistantAppSnapshot $app) -ceq $before) {{
                        Remove-Item -LiteralPath {path} -Force -ErrorAction Stop
                        Write-Output '已校验 Claude 程序文件未被修改，无需回滚。'
                    }}
                }} catch {{ Write-Output "无法确认 Claude 程序文件是否被修改：$_" }}
            }}
        "#,
            path = ps_path(path),
        );
        (record, clear)
    } else {
        (String::new(), String::new())
    };
    let expected_root = package.root();
    let script_content = format!(
        r#"$ErrorActionPreference='Stop'
        [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false
        $OutputEncoding = [Console]::OutputEncoding
        $sid={sid}; $expected={expected}; $full={full}; $app=Join-Path $expected 'app'
        $registered=@(Get-AppxPackage -User $sid -Name Claude -ErrorAction Stop | Where-Object {{ $_.PackageFullName -eq $full -and $_.InstallLocation -eq $expected }})
        if ($registered.Count -ne 1) {{ throw '提权后无法确认原调用用户的 Claude Appx 包。' }}
        if (-not (Test-Path -LiteralPath (Join-Path $app 'Claude.exe'))) {{ throw 'Claude 目标文件不存在。' }}
        & takeown.exe /F $app /A /R /D Y | Out-Null
        if ($LASTEXITCODE -ne 0) {{ throw '获取 Claude app 写权限失败。' }}
        & icacls.exe $app /grant ('*' + $sid + ':(OI)(CI)M') /T /C /Q | Out-Null
        if ($LASTEXITCODE -ne 0) {{ throw '设置 Claude app 写权限失败。' }}
        $service=Get-CimInstance Win32_Service -Filter "Name='CoworkVMService'" -ErrorAction Stop
        $restoreCowork=($service -and $service.State -eq 'Running' -and $service.PathName.Trim().Trim('"') -eq {service_path})
        $failure=$null; $before=$null; $recorded=$false
        try {{
            {record_pending}
            & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File {script} {action} 'zh-CN' {mode_argument} -OriginalUserSid $sid -OriginalUserProfile {profile} -OriginalAppData {roaming} -OriginalLocalAppData {local}
            if ($LASTEXITCODE -ne 0) {{ throw "汉化脚本退出码 $LASTEXITCODE" }}
        }} catch {{
            $failure=$_
            {clear_unchanged}
        }} finally {{
            if ($restoreCowork) {{
                try {{
                    {restore_service}
                    Restore-AssistantCoworkService {service_path}
                }} catch {{
                    if ($failure) {{ throw ("$failure；恢复 Cowork 服务也失败：$_") }}
                    throw
                }}
            }}
        }}
        if ($failure) {{ throw $failure }}
    "#,
        restore_service = RESTORE_COWORK_SERVICE_FUNCTION,
        service_path = ps_path(&package.resources().join("cowork-svc.exe")),
        sid = ps_quote(caller_sid),
        expected = ps_path(&expected_root),
        full = ps_quote(&package.package_full_name),
        script = ps_path(script),
        action = ps_quote(action),
        profile = ps_quote(env::var("USERPROFILE").map_err(|_| "无法读取当前用户配置目录。")?),
        roaming = ps_quote(env::var("APPDATA").map_err(|_| "无法读取当前用户 AppData。")?),
        local = ps_quote(env::var("LOCALAPPDATA").map_err(|_| "无法读取当前用户 LocalAppData。")?),
    );
    Ok(script_content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_patch_io_handles_transient_and_persistent_locks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let output = util::powershell(&format!(
            "& {} -FunctionsPath {}",
            ps_path(&root.join("../tests/windows_patch_io.ps1")),
            ps_path(&root.join("src/windows_patch_io.ps1"))
        ))
        .unwrap();
        assert!(output.contains("PATCH_IO_OK"), "{output}");
    }

    #[test]
    fn failed_apply_transactions_restore_originals_or_retain_recovery_record() {
        const CHILD: &str = "CLAUDE_PATCH_TRANSACTION_TEST";
        if env::var_os(CHILD).is_none() {
            let root = env::temp_dir().join(format!("claude-rollback-test-{}", std::process::id()));
            fs::create_dir_all(&root).unwrap();
            let output = std::process::Command::new(env::current_exe().unwrap())
                .args(["--exact", "patch::tests::failed_apply_transactions_restore_originals_or_retain_recovery_record", "--nocapture"])
                .env(CHILD, "1")
                .env("LOCALAPPDATA", &root)
                .output().unwrap();
            fs::remove_dir_all(root).unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let data = util::data_dir().unwrap();
        fs::create_dir_all(&data).unwrap();
        for case in [
            "first",
            "reapply",
            "initial_restore",
            "validation",
            "rollback_failure",
            "preflight",
            "success",
            "packed_hans",
        ] {
            let root = data.join(case);
            let package = ClaudePackage {
                package_full_name: "fixture".into(),
                version: "1".into(),
                install_location: root.display().to_string(),
                package_family_name: "fixture".into(),
                architecture: "X64".into(),
            };
            fs::create_dir_all(package.resources()).unwrap();
            fs::write(package.exe(), b"original").unwrap();
            let backup = package.resources().join(".zh-cn-backups/original");
            let make_backup = || {
                fs::create_dir_all(backup.join("_app")).unwrap();
                fs::copy(package.exe(), backup.join("_app/Claude.exe")).unwrap();
            };
            let existing = if case == "first" {
                None
            } else {
                make_backup();
                let manifest = BackupManifest {
                    package_full_name: package.package_full_name.clone(),
                    version: package.version.clone(),
                    install_location: package.install_location.clone(),
                    backup_set: backup.display().to_string(),
                    files: collect_backup_files(&backup).unwrap(),
                    applied_mode: Some("safe".into()),
                    engine_sha256: "previous".into(),
                };
                save_manifest(&manifest).unwrap();
                fs::write(package.exe(), b"previous localization").unwrap();
                Some(manifest)
            };
            let engine = Engine {
                work: root.clone(),
                root: root.clone(),
                script: root.join("unused.ps1"),
                sha256: "fixture".into(),
            };
            let operation = OperationState::new();
            let mut actions = Vec::new();
            let mut restores = 0;
            let result = apply_transaction(
                "safe",
                &package,
                existing,
                &engine,
                &operation,
                |action, pending| {
                    actions.push(action.to_string());
                    if case == "preflight" {
                        return Err("fixture preflight failure".into());
                    }
                    if let Some(pending) = pending {
                        use std::io::Write;
                        let mut file = fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(pending_path().unwrap())
                            .unwrap();
                        file.write_all(&serde_json::to_vec(pending).unwrap())
                            .unwrap();
                    }
                    assert!(
                        read_pending().unwrap().is_some(),
                        "missing transaction before {action}"
                    );
                    if action == "uninstall" {
                        restores += 1;
                        if case == "initial_restore" && restores == 1 {
                            fs::write(package.exe(), b"partial restore").unwrap();
                            return Err("fixture initial restore failure".into());
                        }
                        if case == "rollback_failure" && restores == 2 {
                            return Err("fixture rollback failure".into());
                        }
                        fs::copy(backup.join("_app/Claude.exe"), package.exe()).unwrap();
                        return Ok(String::new());
                    }
                    if case == "first" {
                        make_backup();
                    }
                    fs::write(package.exe(), b"partial patch").unwrap();
                    if case == "packed_hans" {
                        let catalog = r#"{"hello":"你好"}"#.as_bytes();
                        fs::write(package.resources().join("zh-CN.json"), catalog).unwrap();
                        write_locale_asar(
                            &package.resources().join("ion-dist.asar"),
                            "zh-Hans.json",
                            catalog,
                        );
                        return Ok(String::new());
                    }
                    if case == "success" {
                        let locale = package.resources().join("ion-dist/i18n/zh-CN.json");
                        fs::create_dir_all(locale.parent().unwrap()).unwrap();
                        fs::write(locale, r#"{"hello":"你好"}"#).unwrap();
                        return Ok(String::new());
                    }
                    if case == "validation" {
                        return Ok(String::new());
                    }
                    Err("fixture patch failure".into())
                },
            );
            if matches!(case, "success" | "packed_hans") {
                assert!(result.is_ok(), "{case}: {:?}", result.err());
                assert_eq!(actions, ["uninstall", "install"]);
                assert!(!pending_path().unwrap().exists());
                let state = state_with_records(&package, read_manifest().unwrap(), None);
                assert_eq!(state.applied_mode.as_deref(), Some("safe"));
            } else {
                let error = result.err().expect("fixture must fail");
                if case == "preflight" {
                    assert!(!pending_path().unwrap().exists());
                    assert_eq!(actions, ["uninstall"]);
                    assert_eq!(fs::read(package.exe()).unwrap(), b"previous localization");
                } else if case == "rollback_failure" {
                    assert!(error.contains("无法证明安全恢复"), "{error}");
                    assert!(pending_path().unwrap().is_file());
                    clear_pending().unwrap();
                } else {
                    assert!(error.contains("已验证回滚"), "{case}: {error}");
                    assert_eq!(fs::read(package.exe()).unwrap(), b"original");
                    assert!(!pending_path().unwrap().exists());
                    assert!(read_manifest().unwrap().unwrap().applied_mode.is_none());
                    assert_eq!(actions.last().unwrap(), "uninstall");
                }
            }
        }
    }

    fn write_locale_asar(path: &Path, language: &str, catalog: &[u8]) {
        let header = serde_json::json!({"files": {"i18n": {"files": {
            language: {"size": catalog.len(), "offset": "3", "integrity": {
                "algorithm": "SHA256", "hash": format!("{:x}", Sha256::digest(catalog))
            }}
        }}}});
        write_test_asar(path, &header, catalog);
    }

    fn write_test_asar(path: &Path, header: &serde_json::Value, catalog: &[u8]) {
        let header = serde_json::to_vec(header).unwrap();
        let payload_size = (4 + header.len() + 3) & !3;
        let header_size = 4 + payload_size;
        let mut archive = Vec::new();
        for value in [
            4,
            header_size as u32,
            payload_size as u32,
            header.len() as u32,
        ] {
            archive.extend_from_slice(&value.to_le_bytes());
        }
        archive.extend_from_slice(&header);
        archive.resize(8 + header_size, 0);
        archive.extend_from_slice(b"pad");
        archive.extend_from_slice(catalog);
        fs::write(path, archive).unwrap();
    }

    #[test]
    fn simplified_chinese_detects_packed_frontend_after_workspace_cleanup() {
        let root = env::temp_dir().join(format!("claude-packed-locale-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("ion-dist.asar");
        write_locale_asar(&archive, "zh-CN.json", r#"{"hello":"你好"}"#.as_bytes());
        // The engine deletes its temporary ion-dist directory after repacking.
        assert!(!root.join("ion-dist").exists());
        let detected = has_simplified_chinese(&root).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert!(detected, "脚本退出成功，但未找到简体中文资源。");
    }

    #[test]
    fn runtime_catalog_takes_precedence_and_must_pass_validation() {
        let root = env::temp_dir().join(format!("claude-hans-{}", std::process::id()));
        let i18n = root.join("ion-dist/i18n");
        fs::create_dir_all(&i18n).unwrap();
        let catalog = r#"{"hello":"你好"}"#.as_bytes();
        fs::write(i18n.join("zh-Hans.json"), catalog).unwrap();
        assert!(has_simplified_chinese(&root).unwrap());
        fs::write(i18n.join("zh-CN.json"), catalog).unwrap();
        fs::write(i18n.join("zh-Hans.json"), b"{}").unwrap();
        assert!(has_simplified_chinese(&root).unwrap_err().contains("为空"));

        let archive = root.join("ion-dist.asar");
        write_locale_asar(&archive, "zh-Hant.json", catalog);
        assert!(!has_simplified_chinese(&root).unwrap());
        let header = serde_json::json!({"files": {"i18n": {"files": {
            "zh-CN.json": {"size": catalog.len(), "offset": "3"},
            "zh-Hans.json": {"size": catalog.len(), "offset": "3", "integrity": {
                "algorithm": "SHA256", "hash": "bad"
            }}
        }}}});
        write_test_asar(&archive, &header, catalog);
        assert!(has_simplified_chinese(&root)
            .unwrap_err()
            .contains("SHA256"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn simplified_chinese_validates_both_layouts_and_rejects_corruption() {
        let root = env::temp_dir().join(format!("claude-locale-validation-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        assert!(!has_simplified_chinese(&root).unwrap());
        let directory = root.join("ion-dist/i18n");
        fs::create_dir_all(&directory).unwrap();
        let catalog = r#"{"hello":"你好"}"#.as_bytes();
        let loose = directory.join("zh-CN.json");
        fs::write(&loose, catalog).unwrap();
        assert!(has_simplified_chinese(&root).unwrap());
        fs::write(&loose, [b"\xef\xbb\xbf".as_slice(), catalog].concat()).unwrap();
        assert!(has_simplified_chinese(&root).unwrap());
        fs::write(&loose, b"not JSON").unwrap();
        assert!(has_simplified_chinese(&root).is_err());
        fs::write(&loose, catalog).unwrap();

        let archive = root.join("ion-dist.asar");
        write_locale_asar(&archive, "en-US.json", catalog);
        assert!(
            !has_simplified_chinese(&root).unwrap(),
            "ASAR takes precedence over leftover workspace"
        );
        write_locale_asar(&archive, "zh-CN.json", catalog);
        assert!(has_simplified_chinese(&root).unwrap());
        let good = fs::read(&archive).unwrap();
        let mut damaged = good.clone();
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&archive, damaged).unwrap();
        assert!(has_simplified_chinese(&root)
            .unwrap_err()
            .contains("SHA256"));
        fs::write(&archive, &good[..good.len() - 1]).unwrap();
        assert!(has_simplified_chinese(&root).unwrap_err().contains("越界"));
        for bytes in [b"not an ASAR".as_slice(), b"{}", b"[]", b"{\"hello\":12}"] {
            write_locale_asar(&archive, "zh-CN.json", bytes);
            assert!(has_simplified_chinese(&root).is_err());
        }
        for entry in [
            serde_json::json!({"size": 10, "offset": u64::MAX.to_string()}),
            serde_json::json!({"size": u64::MAX, "offset": "0"}),
            serde_json::json!({"size": 1, "offset": "0", "unpacked": true}),
            serde_json::json!({"link": "en-US.json"}),
            serde_json::json!({"files": {}}),
        ] {
            write_test_asar(
                &archive,
                &serde_json::json!({"files": {"i18n": {"files": {"zh-CN.json": entry}}}}),
                catalog,
            );
            assert!(has_simplified_chinese(&root).is_err());
        }
        for prefix in [vec![0u8; 16], vec![255u8; 16], vec![4u8; 3]] {
            fs::write(&archive, prefix).unwrap();
            assert!(has_simplified_chinese(&root).is_err());
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "Read-only validation of a caller-supplied localized resources directory"]
    fn simplified_chinese_validates_supplied_resources() {
        let root = PathBuf::from(
            env::var_os("CLAUDE_ASSISTANT_RESOURCES_FIXTURE").expect("resources fixture required"),
        );
        assert!(has_simplified_chinese(&root).unwrap());
    }

    #[test]
    fn damaged_catalog_keeps_backup_and_restore_available() {
        let root = env::temp_dir().join(format!("claude-locale-recovery-{}", std::process::id()));
        let package = ClaudePackage {
            version: "4.4212.0.0".into(),
            architecture: "X64".into(),
            package_full_name: "Claude_fixture".into(),
            package_family_name: "Claude_pzs8sxrjxfjjc".into(),
            install_location: root.display().to_string(),
        };
        let resources = package.resources();
        let backup = resources.join(".zh-cn-backups/fixture");
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("ion-dist.asar"), b"original archive").unwrap();
        let manifest = BackupManifest {
            package_full_name: package.package_full_name.clone(),
            version: package.version.clone(),
            install_location: package.install_location.clone(),
            backup_set: backup.display().to_string(),
            files: collect_backup_files(&backup).unwrap(),
            applied_mode: Some("safe".into()),
            engine_sha256: "fixture".into(),
        };
        let archive = resources.join("ion-dist.asar");
        write_locale_asar(&archive, "zh-CN.json", br#"{"hello":"translated"}"#);
        let healthy = state_with_records(&package, Some(manifest.clone()), None);
        assert_eq!(healthy.applied_mode.as_deref(), Some("safe"));
        assert!(healthy.validation_error.is_none());

        fs::write(&archive, b"truncated ASAR").unwrap();
        let damaged = state_with_records(&package, Some(manifest), None);
        assert!(damaged.backup_ready);
        assert!(!damaged.recovery_required && !damaged.external_localization);
        assert!(damaged.applied_mode.is_none());
        assert!(damaged.validation_error.is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn engine_arguments_bind_for_current_and_legacy_parameters() {
        let root = env::temp_dir().join(format!("engine-arguments-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let script = root.join("engine.ps1");
        for legacy in [false, true] {
            let extra = if legacy {
                ", [ValidateSet('safe','official')][string]$PatchMode"
            } else {
                ""
            };
            util::write_script(&script, &format!(
                "param([string]$Action, [string]$Language, [string]$OriginalUserSid{extra})\nif ($args.Count) {{ throw 'Unexpected arguments' }}\nWrite-Output \"$Action/$Language/$OriginalUserSid\""
            )).unwrap();
            let argument = engine_mode_argument(&script).unwrap();
            assert_eq!(argument.contains("-PatchMode"), legacy);
            let output = util::powershell(&format!(
                "& {} install 'zh-CN' {argument} -OriginalUserSid 'caller'",
                ps_path(&script)
            ))
            .unwrap();
            assert_eq!(output, "install/zh-CN/caller");
            assert!(!argument.contains("official"));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pending_record_requires_preflight_and_survives_unless_app_is_unchanged() {
        let root = env::temp_dir().join(format!("issue-2-regression-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let package = ClaudePackage {
            package_full_name: "fixture".into(),
            version: "1".into(),
            install_location: root.join("package").display().to_string(),
            package_family_name: "fixture".into(),
            architecture: "X64".into(),
        };
        let pending = PendingPatch {
            package_full_name: package.package_full_name.clone(),
            version: package.version.clone(),
            install_location: package.install_location.clone(),
            engine_sha256: "fixture".into(),
        };
        let resources = package.resources();
        fs::write(root.join("unused.ps1"), "param([string]$PatchMode)").unwrap();
        let record = root.join("pending.json");
        let wrapper = engine_wrapper(
            &root.join("unused.ps1"),
            &package,
            "install",
            Some((&pending, &record)),
        )
        .unwrap();
        for (stage, expected, recorded) in [
            ("identity", "提权后无法确认", false),
            ("takeown", "获取 Claude app 写权限失败", false),
            ("icacls", "设置 Claude app 写权限失败", false),
            // Issue #15: the engine stopped before touching any file.
            ("unchanged", "fixture engine failed", false),
            // Every possible change must keep the record, with or without a backup.
            ("added", "fixture engine failed", true),
            ("removed", "fixture engine failed", true),
            ("empty_backup", "fixture engine failed", true),
            ("unreadable_before", "无法记录汉化前的文件状态", true),
            ("modified", "fixture engine failed", true),
        ] {
            let _ = fs::remove_file(&record);
            let _ = fs::remove_dir_all(package.root());
            fs::create_dir_all(&resources).unwrap();
            fs::write(package.exe(), "fixture").unwrap();
            fs::write(resources.join("app.asar"), "original").unwrap();
            // Run the real wrapper with only OS mutations and the engine replaced.
            // It never touches an installed package or invokes UAC.
            let mocks = format!(
                r#"
                $stage={stage}
                $lock=$null
                if ($stage -eq 'unreadable_before') {{
                    $lock=[IO.File]::Open((Join-Path {resources} 'app.asar'), [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::None)
                }}
                function Get-AppxPackage {{ if ($stage -ne 'identity') {{ [pscustomobject]@{{ PackageFullName='fixture'; InstallLocation={location} }} }} }}
                function takeown.exe {{ $global:LASTEXITCODE=[int]($stage -eq 'takeown') }}
                function icacls.exe {{ $global:LASTEXITCODE=[int]($stage -eq 'icacls') }}
                function Get-CimInstance {{ }}
                function powershell.exe {{
                    if ($lock) {{ $lock.Dispose(); $lock=$null }}
                    if (-not (Test-Path -LiteralPath {record})) {{ throw 'missing transaction record before engine writes' }}
                    $asar=Join-Path {resources} 'app.asar'
                    switch ($stage) {{
                        'added' {{ [IO.File]::WriteAllText((Join-Path {resources} 'zh-CN.json'), '{{}}') }}
                        'removed' {{ Remove-Item -LiteralPath $asar }}
                        'empty_backup' {{ New-Item -ItemType Directory -Path (Join-Path {resources} '.zh-cn-backups') | Out-Null }}
                        'modified' {{
                            # Same size and timestamp: only the content reveals the change.
                            $time=[IO.File]::GetLastWriteTimeUtc($asar)
                            [IO.File]::WriteAllText($asar, 'modified')
                            [IO.File]::SetLastWriteTimeUtc($asar, $time)
                        }}
                    }}
                    throw 'fixture engine failed'
                }}
            "#,
                resources = ps_path(&resources),
                stage = ps_quote(stage),
                location = ps_quote(&package.install_location),
                record = ps_path(&record)
            );
            let script = root.join("wrapper.ps1");
            util::write_script(&script, &format!("{mocks}\n{wrapper}")).unwrap();
            let error = util::run_script(&script).unwrap_err();
            assert!(error.contains(expected), "{stage}: {error}");
            assert_eq!(record.exists(), recorded, "{stage}");
        }
        let saved: PendingPatch = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        assert_eq!(saved.install_location, package.install_location);
        assert_eq!(saved.engine_sha256, pending.engine_sha256);
        // An existing recovery record must never be overwritten or cleared.
        fs::write(&record, "previous transaction").unwrap();
        assert!(util::run_script(&root.join("wrapper.ps1")).is_err());
        assert_eq!(fs::read_to_string(&record).unwrap(), "previous transaction");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[ignore = "Downloads the live engine twice in an isolated process; no Claude writes"]
    fn live_engine_cache_reuses_validated_archive() {
        let root = env::temp_dir().join(format!("engine-cache-live-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let original = env::var_os("LOCALAPPDATA");
        env::set_var("LOCALAPPDATA", &root);
        let operation = OperationState::new();
        let first = fetch_engine(&operation).unwrap();
        let second = fetch_engine(&operation).unwrap();
        assert_eq!(first.sha256, second.sha256);
        assert_ne!(first.root, second.root);
        assert!(operation
            .snapshot()
            .logs
            .iter()
            .any(|line| line.contains("复用本地缓存")));
        println!("{}", operation.snapshot().logs.join("\n"));
        if let Some(original) = original {
            env::set_var("LOCALAPPDATA", original);
        } else {
            env::remove_var("LOCALAPPDATA");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reused_frontend_patch_translates_text_and_effort_without_structural_edits() {
        let root = std::env::temp_dir().join(format!(
            "claude-windows-cn-frontend-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let assets = root.join("ion-dist/assets/v1");
        fs::create_dir_all(&assets).unwrap();
        let input = r#"const a="Hello"; const keep="structural"; const efforts=["low","medium","high","xhigh","max"]; const menu={label:e.name,value:e.id,checked:x===e.id,onSelect:()=>setEffort(e.id,!1)}"#;
        let bundle = assets.join("fixture.js");
        fs::write(&bundle, input).unwrap();
        let script = format!(
            r#"
$ErrorActionPreference='Stop'
$Utf8NoBom=New-Object System.Text.UTF8Encoding $false
function Get-FrontendHardcodedReplacements {{ param($Language); return @(@('Hello','你好'),@('structural','不得替换')) }}
function Test-StructuralJsReplacement {{ param($Source); return ($Source -eq 'structural') }}
function Test-PlainUiTextReplacement {{ param($Source); return $true }}
function Backup-ModifiedFile {{ param($ResourcesPath,$File); Copy-Item -LiteralPath $File -Destination ($File+'.original') }}
{patch}
Patch-HardcodedFrontendStrings {root} 'zh-CN'
"#,
            patch = FAST_HARDCODED_FRONTEND_PATCH_FUNCTION,
            root = ps_path(&root)
        );
        let script_path = root.join("check.ps1");
        util::write_script(&script_path, &script).unwrap();
        let result = util::run_script(&script_path);
        let output = fs::read_to_string(&bundle).unwrap();
        let backup = fs::read_to_string(assets.join("fixture.js.original"));
        fs::remove_dir_all(&root).unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert!(output.contains(r#"const a="你好""#), "{output}");
        assert!(output.contains(r#"const keep="structural""#));
        assert!(
            output.contains(
                r#"label:({low:"低",medium:"中",high:"高",xhigh:"超高",max:"最高"}[e.id]??e.name)"#
            ),
            "{output}"
        );
        assert_eq!(backup.unwrap(), input);
    }

    #[test]
    fn cowork_restore_rejects_foreign_service_and_preserves_running_state() {
        let script = format!(
            r#"
$ErrorActionPreference='Stop'
$script:state='Stopped'; $script:path='C:\fixture\cowork-svc.exe'; $script:starts=0
function Get-CimInstance {{ [pscustomobject]@{{State=$script:state;PathName=$script:path}} }}
function Start-Service {{ $script:starts++; $script:state='Running' }}
{restore}
Restore-AssistantCoworkService 'C:\fixture\cowork-svc.exe'
Restore-AssistantCoworkService 'C:\fixture\cowork-svc.exe'
if ($script:starts -ne 1) {{ throw 'Expected exactly one service restart' }}
$script:state='Stopped'; $script:path='C:\foreign\cowork-svc.exe'
$rejected=$false
try {{ Restore-AssistantCoworkService 'C:\fixture\cowork-svc.exe' }} catch {{ $rejected=$true }}
if (-not $rejected -or $script:starts -ne 1) {{ throw 'Foreign service must not be started' }}
"#,
            restore = RESTORE_COWORK_SERVICE_FUNCTION
        );
        assert!(util::powershell(&script).is_ok());
    }

    #[test]
    fn write_access_adapter_preserves_probe_results_without_acl_changes() {
        let source = r#"
function Test-WriteAccess {
    param([string]$Path)
    return $script:writable
}
function Grant-WriteAccess {
    param([string]$Path)
    throw 'Engine must not change ACLs'
}
function Enable-WriteAccess {
    param([string]$ResourcesPath)
    return (Grant-WriteAccess $ResourcesPath)
}
function Assert-WriteAccess {
    param([string]$ResourcesPath, [string]$Stage)
    if (Enable-WriteAccess $ResourcesPath) { return }
    throw "Write access denied: $Stage"
}
"#;
        let adapted = adapt_write_access(source).unwrap();
        let script = format!(
            r#"$ErrorActionPreference='Stop'
{adapted}
$script:writable=$true
Assert-WriteAccess $env:TEMP 'install'
$script:writable=$false
foreach ($stage in @('install', 'uninstall')) {{
    $failure=$null
    try {{ Assert-WriteAccess $env:TEMP $stage }} catch {{ $failure=$_.Exception.Message }}
    if ($failure -ne "Write access denied: $stage") {{ throw 'Unwritable paths must fail' }}
}}
$missing=Join-Path $env:TEMP ([guid]::NewGuid().ToString('N'))
if (-not (Grant-WriteAccess $missing)) {{ throw 'Optional missing paths should be skipped' }}
"#
        );
        util::powershell(&script).unwrap();
        assert!(adapt_write_access(
            &source.replace("function Test-WriteAccess {", "function MissingProbe {")
        )
        .is_err());
        assert!(adapt_write_access(
            &source.replace("function Grant-WriteAccess {", "function MissingGrant {")
        )
        .is_err());
        assert!(adapt_write_access("unknown engine").is_err());
        assert!(adapt_write_access(
            "Enable-WriteAccess $resourcesPath\nEnable-WriteAccess $resourcesPath"
        )
        .is_err());
        assert!(!adapt_write_access("Enable-WriteAccess $resourcesPath")
            .unwrap()
            .contains("Enable-WriteAccess $resourcesPath"));
    }

    #[test]
    fn cowork_backup_adapter_preserves_legacy_and_rejects_unknown_layout() {
        let legacy = "function Install-WindowsLanguagePack { }";
        assert_eq!(adapt_cowork_backup(legacy).unwrap(), legacy);
        let source = r#"function New-BackupSet { }
function Patch-CoworkService {
    $backupDir = Join-Path $backupRoot "init-backup"
}"#;
        assert!(adapt_cowork_backup(&source.replace("init-backup", "unknown")).is_err());
        assert!(adapt_cowork_backup(&source.replace("New-BackupSet", "Unknown")).is_err());
        assert!(adapt_cowork_backup(&format!("{source}\n{source}")).is_err());
    }

    #[test]
    fn engine_adapter_parses_shared_shutdown_and_reused_frontend_function() {
        let root = std::env::temp_dir().join(format!(
            "claude-windows-cn-adapter-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("scripts")).unwrap();
        // A supplied upstream snapshot exercises the same adapter without executing it.
        let source = if let Ok(path) = env::var("CLAUDE_ASSISTANT_ENGINE_FIXTURE") {
            fs::read_to_string(path).unwrap()
        } else {
            let mut source = String::from("\u{feff}param([string]$Fixture = 'ok')\n$script:DetectedUnpackagedClaudePaths = @(Get-UnpackagedClaudePaths)\n");
            source.push_str(r#"
function Test-WriteAccess { param([string]$Path) return $true }
function Grant-WriteAccess { param([string]$Path) throw 'Unexpected ACL change' }
function Enable-WriteAccess { param([string]$ResourcesPath) return (Grant-WriteAccess $ResourcesPath) }
function Assert-WriteAccess {
    param([string]$ResourcesPath, [string]$Stage)
    if (Enable-WriteAccess $ResourcesPath) { return }
    throw "Write access denied: $Stage"
}
function Get-BackupRoot { param($ResourcesPath) return (Join-Path $ResourcesPath '.zh-cn-backups') }
function New-BackupSet {
    param($ResourcesPath)
    return (Get-ChildItem -LiteralPath (Get-BackupRoot $ResourcesPath) -Directory | Select-Object -First 1).FullName
}
function Patch-CoworkService {
    param($ResourcesPath)
    $backupRoot = Get-BackupRoot $ResourcesPath
    $svcPath = Join-Path $ResourcesPath 'cowork-svc.exe'
    # The upstream backup block; binary instruction patching is outside this fixture.
    $backupDir = Join-Path $backupRoot "init-backup"
    New-Item -ItemType Directory -Path $backupDir -Force | Out-Null
    $backupFileTarget = Join-Path $backupDir "cowork-svc.exe"
    if (-not (Test-Path -LiteralPath $backupFileTarget)) {
        Copy-Item -LiteralPath $svcPath -Destination $backupFileTarget -Force
    }
}
"#);
            for name in [
                "Find-ClaudePath",
                "Get-ClaudeConfigPaths",
                "Test-ClaudeDesktopProcessPath",
                "Stop-ClaudeProcesses",
                "Remove-LegacyAppxForkArtifacts",
                "Repair-ClaudeDesktopShortcut",
                "Start-CoworkVMService",
                "Restart-Claude",
                "Invoke-PreInstallCleanup",
                "Restore-LatestBackup",
                "Uninstall-WindowsLanguagePack",
                "Patch-HardcodedFrontendStrings",
            ] {
                source.push_str(&format!("function {name} {{ }}\n"));
            }
            source
        };
        let script = root.join("scripts/install_windows.ps1");
        fs::write(&script, &source).unwrap();
        let engine = Engine {
            work: root.clone(),
            root: root.clone(),
            script,
            sha256: String::new(),
        };
        let package = ClaudePackage {
            version: "1.0.0.0".into(),
            package_full_name: "Claude_1.0.0.0_x64__pzs8sxrjxfjjc".into(),
            package_family_name: "Claude_pzs8sxrjxfjjc".into(),
            install_location: r"C:\Program Files\WindowsApps\Claude_1.0.0.0_x64__pzs8sxrjxfjjc"
                .into(),
            architecture: "X64".into(),
        };
        let adapted = adapt_engine(&engine, &package).unwrap();
        let wrapper = engine_wrapper(&adapted, &package, "install", None).unwrap();
        assert_eq!(
            wrapper.contains("-PatchMode"),
            source.contains("$PatchMode")
        );
        let output = fs::read_to_string(&adapted).unwrap();
        assert!(!output.contains("Enable-WriteAccess $resourcesPath"));
        assert!(output.contains("function Stop-ClaudeProcesses {\n$ErrorActionPreference"));
        assert!(output.contains("GetOwnerSid"));
        assert!(output.contains("__effortLabelReplacementCount"));
        if source.contains("function Patch-CoworkService {") {
            let resources = root.join("resources");
            let backup_root = resources.join(".zh-cn-backups");
            let backup = backup_root.join("20261101-120000");
            fs::create_dir_all(&backup).unwrap();
            fs::write(backup.join("ion-dist.asar"), b"original frontend").unwrap();
            let service = resources.join("cowork-svc.exe");
            fs::write(&service, b"original service").unwrap();
            let original_hash = util::sha256(&service).unwrap();
            // Execute the real backup statements from the adapted function, including when
            // a full upstream snapshot is supplied. Never run its installer or service control.
            let load = format!(
                r#"$ErrorActionPreference='Stop'
$tokens=$null; $errors=$null
$ast=[System.Management.Automation.Language.Parser]::ParseFile({path}, [ref]$tokens, [ref]$errors)
$functions=$ast.FindAll({{param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst]}}, $true)
foreach ($name in @('Get-BackupRoot','New-BackupSet','Invoke-AssistantFileRetry','Restore-LatestBackup')) {{
    $definition=@($functions | Where-Object {{ $_.Name -eq $name }})
    if ($definition.Count -ne 1) {{ throw "Missing function: $name" }}
    . ([scriptblock]::Create($definition[0].Extent.Text))
}}
$ResourcesPath={resources}
$backupRoot=Get-BackupRoot $ResourcesPath
$svcPath=Join-Path $ResourcesPath 'cowork-svc.exe'
"#,
                path = ps_path(&adapted),
                resources = ps_path(&resources),
            );
            let patch_backup = format!(
                r#"{load}
$patch=$functions | Where-Object {{ $_.Name -eq 'Patch-CoworkService' }}
$statements=@($patch.Body.EndBlock.Statements)
$start=-1
for ($i=0; $i -lt $statements.Count; $i++) {{
    if ($statements[$i].Extent.Text.StartsWith('$backupDir =')) {{ $start=$i; break }}
}}
if ($start -lt 0) {{ throw 'Cowork backup block not found' }}
$block=[scriptblock]::Create(($statements[$start..($start+3)] | ForEach-Object {{ $_.Extent.Text }}) -join "`n")
. $block
[IO.File]::WriteAllText($svcPath, 'patched service')
. $block
"#
            );
            // First apply and reapply must both retain the original service and one backup set.
            for _ in 0..2 {
                util::powershell(&patch_backup).unwrap();
                assert_eq!(unique_backup_set(&backup_root).unwrap(), backup);
                let files = collect_backup_files(&backup).unwrap();
                assert_eq!(files.len(), 2);
                assert!(files.iter().any(|file| {
                    file.relative_path == "cowork-svc.exe" && file.sha256 == original_hash
                }));
                assert_ne!(util::sha256(&service).unwrap(), original_hash);
                // Manual restore and failed-apply rollback share this adapted entry point.
                util::powershell(&format!("{load}\nRestore-LatestBackup $ResourcesPath")).unwrap();
                assert_eq!(util::sha256(&service).unwrap(), original_hash);
                assert_eq!(
                    fs::read(resources.join("ion-dist.asar")).unwrap(),
                    b"original frontend"
                );
            }
        }
        if source.contains("function Assert-WriteAccess {") {
            // Run only the adapted restore entry point with isolated dependencies.
            // A failed probe must stop before any backup file can be copied.
            let resources = root.join("isolated");
            for path in LOOSE_HANS_FILES {
                let file = resources.join(path);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, b"fixture").unwrap();
            }
            assert!(has_localization_assets(&resources));
            let restore_check = format!(
                r#"$ErrorActionPreference='Stop'
$tokens=$null; $errors=$null
$ast=[System.Management.Automation.Language.Parser]::ParseFile({path}, [ref]$tokens, [ref]$errors)
$entry=$ast.Find({{param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Uninstall-WindowsLanguagePack'}}, $true)
. ([scriptblock]::Create($entry.Extent.Text))
function Get-ClaudeResourcesPath {{ return @{{Resources={resources}}} }}
function Stop-ClaudeProcesses {{ }}
function Assert-WriteAccess {{ if (-not $script:writable) {{ throw 'probe denied' }} }}
function Restore-LatestBackup {{ $script:restored=$true }}
function Remove-LanguageFiles {{ }}
function Set-ClaudeLocale {{ }}
$script:writable=$false; $script:restored=$false; $failure=$null
try {{ Uninstall-WindowsLanguagePack }} catch {{ $failure=$_.Exception.Message }}
if ($failure -ne 'probe denied' -or $script:restored) {{ throw 'Restore must check access before copying' }}
$script:writable=$true
Uninstall-WindowsLanguagePack
if (-not $script:restored) {{ throw 'Writable restore must proceed' }}
"#,
                path = ps_path(&adapted),
                resources = ps_path(&resources),
            );
            let archive = resources.join("ion-dist.asar");
            let desktop = resources.join("zh-CN.json");
            fs::write(&desktop, b"desktop").unwrap();
            fs::write(&archive, b"packed").unwrap();
            util::powershell(&restore_check).unwrap();
            assert!(LOOSE_HANS_FILES.iter().all(|p| resources.join(p).is_file()));
            fs::remove_file(archive).unwrap();
            util::powershell(&restore_check).unwrap();
            fs::remove_file(desktop).unwrap();
            assert!(!has_localization_assets(&resources));
            let unrelated = resources.join("ion-dist/i18n/zh-Hans.json");
            fs::write(&unrelated, b"unrelated").unwrap();
            util::powershell(&restore_check).unwrap();
            assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
        }
        if !source.contains("Disable-FridaResidentForDiskInstall") {
            let legacy =
                "function Disable-FridaResidentForDiskInstall { throw 'legacy side effect' }";
            fs::write(&engine.script, format!("{source}\n{legacy}")).unwrap();
            let adapted = adapt_engine(&engine, &package).unwrap();
            let output = fs::read_to_string(adapted).unwrap();
            assert!(output.contains("function Disable-FridaResidentForDiskInstall { }"));
            assert!(!output.contains("legacy side effect"));
            // A dangling call still signals an incompatible engine, not a removed feature.
            fs::write(
                &engine.script,
                format!("{source}\nDisable-FridaResidentForDiskInstall"),
            )
            .unwrap();
            assert!(adapt_engine(&engine, &package)
                .unwrap_err()
                .contains("最新引擎缺少 Disable-FridaResidentForDiskInstall"));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "Downloads latest engine and patches an isolated official MSIX copy; run alone"]
    fn official_msix_isolated_patch_roundtrip() {
        let msix = PathBuf::from(
            env::var("CLAUDE_ASSISTANT_MSIX_FIXTURE").expect("MSIX fixture required"),
        );
        let reviewed = fs::read_to_string(
            env::var("CLAUDE_ASSISTANT_ENGINE_FIXTURE").expect("Reviewed engine snapshot required"),
        )
        .unwrap();
        let root = env::temp_dir().join(format!(
            "claude-windows-cn-roundtrip-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        println!("ISOLATED_EVIDENCE={}", root.display());
        for (key, directory) in [
            ("APPDATA", "roaming"),
            ("LOCALAPPDATA", "local"),
            ("USERPROFILE", "profile"),
        ] {
            let directory = root.join(directory);
            fs::create_dir_all(&directory).unwrap();
            env::set_var(key, directory);
        }
        env::set_var("CLAUDE_ZH_SKIP_UPDATE_CHECK", "1");
        let package_root = root.join("official-package");
        util::powershell(&format!(r#"
$ErrorActionPreference='Stop'
if ((Get-AuthenticodeSignature -LiteralPath {msix}).Status -ne 'Valid') {{ throw 'MSIX signature invalid' }}
Add-Type -AssemblyName System.IO.Compression.FileSystem
[System.IO.Compression.ZipFile]::ExtractToDirectory({msix}, {target})
"#, msix=ps_path(&msix), target=ps_path(&package_root))).unwrap();
        let package = ClaudePackage {
            version: "2.7032.0.0".into(),
            architecture: "X64".into(),
            package_full_name: "Claude_2.7032.0.0_x64__pzs8sxrjxfjjc".into(),
            package_family_name: "Claude_pzs8sxrjxfjjc".into(),
            install_location: package_root.display().to_string(),
        };
        let original_exe = util::sha256(&package.exe()).unwrap();
        let original_asar = util::sha256(&package.resources().join("app.asar")).unwrap();
        let operation = OperationState::new();
        let mut evidence = Vec::new();
        let mut manifest = None;
        for (index, (action, mode)) in [
            ("install", "safe"),
            ("uninstall", "safe"),
            ("install", "safe"),
            ("uninstall", "safe"),
        ]
        .into_iter()
        .enumerate()
        {
            let engine = fetch_engine(&operation).unwrap();
            let source = fs::read_to_string(&engine.script).unwrap();
            assert_eq!(
                source.trim_start_matches('\u{feff}').replace("\r\n", "\n"),
                reviewed
                    .trim_start_matches('\u{feff}')
                    .replace("\r\n", "\n"),
                "Latest engine changed; review its side effects before executing"
            );
            let script = adapt_engine(&engine, &package).unwrap();
            let mode_argument = engine_mode_argument(&script).unwrap();
            let content = fs::read_to_string(&script).unwrap().replace(
                "Global\\ClaudeDesktopZhCn-Installer",
                &format!("Local\\ClaudeWindowsCN-Isolated-{}", std::process::id()),
            );
            util::write_script(&script, content.trim_start_matches('\u{feff}')).unwrap();
            let wrapper = root.join(format!("isolated-{index}-{action}-{mode}.ps1"));
            util::write_script(&wrapper, &format!(r#"
$ErrorActionPreference='Stop'
[Console]::OutputEncoding=New-Object System.Text.UTF8Encoding $false
function Get-AppxPackage {{ [pscustomobject]@{{PackageFullName={full}; InstallLocation={target}}} }}
function Get-CimInstance {{ param($ClassName,$Filter); if ($ClassName -notin @('Win32_Process','Win32_Service')) {{ throw 'Unexpected CIM query' }} }}
function Invoke-CimMethod {{ throw 'Forbidden process mutation in isolated test' }}
function Get-Service {{ throw 'Forbidden service access in isolated test' }}
function Start-Service {{ throw 'Forbidden service start in isolated test' }}
function Stop-Service {{ throw 'Forbidden service stop in isolated test' }}
function Start-Process {{ throw 'Forbidden process start in isolated test' }}
function Stop-Process {{ throw 'Forbidden process stop in isolated test' }}
function Set-Acl {{ throw 'Forbidden ACL mutation in isolated test' }}
function New-ItemProperty {{ throw 'Forbidden registry mutation in isolated test' }}
function Remove-ItemProperty {{ throw 'Forbidden registry mutation in isolated test' }}
function Add-AppxPackage {{ throw 'Forbidden registration in isolated test' }}
function Remove-AppxPackage {{ throw 'Forbidden registration in isolated test' }}
function taskkill {{ throw 'Forbidden process kill in isolated test' }}
& {script} {action} 'zh-CN' {mode_argument}
exit $LASTEXITCODE
"#, full=ps_quote(&package.package_full_name), target=ps_path(&package_root), script=ps_path(&script), action=ps_quote(action))).unwrap();
            let result = util::run_script(&wrapper);
            fs::write(
                root.join(format!("{index}-{action}-{mode}.log")),
                result
                    .as_ref()
                    .map(String::as_str)
                    .unwrap_or_else(|error| error.as_str()),
            )
            .unwrap();
            assert!(
                result.is_ok(),
                "step {index}: {result:?}; evidence={}",
                root.display()
            );
            if action == "install" {
                let set = unique_backup_set(&package.resources().join(".zh-cn-backups")).unwrap();
                let files = collect_backup_files(&set).unwrap();
                assert!(!files.is_empty());
                assert!(package
                    .resources()
                    .join("ion-dist/i18n/zh-CN.json")
                    .is_file());
                manifest = Some(BackupManifest {
                    package_full_name: package.package_full_name.clone(),
                    version: package.version.clone(),
                    install_location: package.install_location.clone(),
                    backup_set: set.display().to_string(),
                    files,
                    applied_mode: Some(mode.into()),
                    engine_sha256: engine.sha256.clone(),
                });
                validate_backup(manifest.as_ref().unwrap(), &package).unwrap();
            } else {
                verify_restored(manifest.as_ref().unwrap(), &package).unwrap();
            }
            let exe = util::sha256(&package.exe()).unwrap();
            let asar = util::sha256(&package.resources().join("app.asar")).unwrap();
            assert_eq!(exe, original_exe);
            assert_eq!(asar, original_asar);
            let locale: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(root.join("roaming/Claude/config.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(
                locale["locale"],
                if action == "install" {
                    "zh-CN"
                } else {
                    "en-US"
                }
            );
            evidence.push(serde_json::json!({"step":index,"action":action,"mode":mode,"engineSha256":engine.sha256,"exeSha256":exe,"asarSha256":asar,"backupFiles":manifest.as_ref().unwrap().files.len(),"locale":locale["locale"],"ok":true}));
            fs::write(
                root.join("results.json"),
                serde_json::to_vec_pretty(&evidence).unwrap(),
            )
            .unwrap();
            println!("ISOLATED_STEP_OK {index} {action} {mode}");
        }
    }

    #[test]
    fn backup_path_cannot_escape_package() {
        assert!(validate_relative("..\\other").is_err());
        assert!(validate_relative(r"C:\Windows\system.ini").is_err());
        assert!(validate_relative("ion-dist\\assets\\x.js").is_ok());
    }

    #[test]
    fn script_adapter_requires_existing_function() {
        assert!(replace_function("function X { return 1 }", "Y", "function Y {}").is_err());
        let source = "function Stop-ClaudeProcessesGracefully { return 1 }\nfunction Stop-ClaudeProcesses { return 2 }";
        let adapted = replace_function(
            source,
            "Stop-ClaudeProcesses",
            "function Stop-ClaudeProcesses { return 3 }",
        )
        .unwrap();
        assert!(adapted.contains("function Stop-ClaudeProcessesGracefully { return 1 }"));
        assert!(!adapted.contains("return 2"));
        assert!(adapted.contains("return 3"));
    }

    #[test]
    fn detects_existing_localization_assets() {
        let root = std::env::temp_dir().join(format!(
            "claude-windows-cn-assets-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        assert!(!has_localization_assets(&root));
        fs::create_dir(root.join(".zh-cn-backups")).unwrap();
        assert!(has_localization_assets(&root));
        assert!(unique_backup_set(&root.join(".zh-cn-backups")).is_err());
        fs::create_dir(root.join(".zh-cn-backups").join("only-set")).unwrap();
        assert!(unique_backup_set(&root.join(".zh-cn-backups")).is_ok());
        fs::create_dir(root.join(".zh-cn-backups").join("unknown-set")).unwrap();
        assert!(unique_backup_set(&root.join(".zh-cn-backups")).is_err());
        fs::remove_dir_all(root.join(".zh-cn-backups")).unwrap();
        let i18n = root.join("ion-dist").join("i18n");
        fs::create_dir_all(&i18n).unwrap();
        fs::write(i18n.join("zh-CN.json"), "{}").unwrap();
        assert!(has_localization_assets(&root));
        fs::remove_dir_all(root).unwrap();
    }
}
