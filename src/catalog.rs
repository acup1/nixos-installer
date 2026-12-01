use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::net::Ipv6Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceMode {
    Local,
    Pinned,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    pub repository: String,
    pub reference: String,
    pub mode: SourceMode,
}

impl SourceSpec {
    pub fn follows_remote_head(&self) -> bool {
        self.mode == SourceMode::Pinned && self.reference == "HEAD"
    }
}

#[derive(Clone, Debug)]
pub enum LocalUpdateStatus {
    Available(LocalUpdate),
    Blocked(String),
}

#[derive(Clone, Debug)]
pub struct LocalUpdate {
    pub commits: u64,
    checkout: PathBuf,
    branch: String,
    head: String,
    upstream: Upstream,
    target: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Upstream {
    tracking_ref: String,
    remote: String,
    remote_ref: String,
}

#[derive(Clone, Debug)]
pub struct CatalogSource {
    pub spec: SourceSpec,
    pub checkout: PathBuf,
    pub revision: Option<String>,
    pub modules: Vec<CatalogModule>,
}

#[derive(Clone, Debug)]
pub struct CatalogModule {
    pub path: String,
    pub manifest: Manifest,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Layer {
    Nixos,
    Darwin,
    Home,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Linux,
    Darwin,
}

#[derive(Clone, Debug)]
pub struct Target {
    pub platform: Platform,
    pub system: String,
}

impl Target {
    pub fn new(platform: Platform, architecture: &str) -> Self {
        let os = match platform {
            Platform::Linux => "linux",
            Platform::Darwin => "darwin",
        };
        Self {
            platform,
            system: format!("{architecture}-{os}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionKind {
    Bool,
    Integer,
    String,
    StringList,
    Packages,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestOption {
    pub layer: Layer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<Platform>>,
    #[serde(
        default,
        deserialize_with = "deserialize_string_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub systems: Option<Vec<String>>,
    pub path: Vec<String>,
    pub title: String,
    pub description: String,
    #[serde(rename = "type")]
    pub kind: OptionKind,
    #[serde(
        default,
        deserialize_with = "deserialize_string_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub choices: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(
        default,
        rename = "defaultsByPlatform",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub defaults_by_platform: BTreeMap<Platform, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Manifest {
    pub schema_version: u32,
    pub title: String,
    pub description: String,
    pub layers: BTreeMap<Layer, Vec<Platform>>,
    #[serde(
        default,
        deserialize_with = "deserialize_string_list",
        skip_serializing_if = "Option::is_none"
    )]
    pub systems: Option<Vec<String>>,
    #[serde(default)]
    pub options: Vec<ManifestOption>,
}

#[derive(Deserialize, Serialize)]
struct CacheRecord {
    spec: SourceSpec,
    revision: String,
}

const MAX_JSON_SIZE: u64 = 256 * 1024;
static NEXT_CHECKOUT: AtomicU64 = AtomicU64::new(0);

impl OptionKind {
    pub fn accepts(self, value: &Value) -> bool {
        match self {
            Self::Bool => value.is_boolean(),
            Self::Integer => value.as_i64().is_some(),
            Self::String => value.is_string(),
            Self::StringList | Self::Packages => value.as_array().is_some_and(|entries| {
                entries.iter().all(|entry| {
                    entry.as_str().is_some_and(|text| {
                        self == Self::StringList || text.split('.').all(valid_package_segment)
                    })
                })
            }),
        }
    }
}

fn deserialize_string_list<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

impl ManifestOption {
    pub fn default_for(&self, platform: Platform) -> Option<&Value> {
        self.defaults_by_platform
            .get(&platform)
            .or(self.default.as_ref())
    }

    pub fn accepts(&self, value: &Value) -> bool {
        self.kind.accepts(value)
            && self.choices.as_ref().is_none_or(|choices| {
                value
                    .as_str()
                    .is_some_and(|value| choices.iter().any(|choice| choice == value))
            })
    }
}

impl Manifest {
    pub fn supports(&self, platform: Platform) -> bool {
        self.layers
            .values()
            .any(|platforms| platforms.contains(&platform))
    }

    pub fn available_on(&self, target: &Target) -> bool {
        self.supports(target.platform)
            && self
                .systems
                .as_ref()
                .is_none_or(|systems| systems.contains(&target.system))
    }

    pub fn option_available_on(&self, option: &ManifestOption, target: &Target) -> bool {
        self.available_on(target)
            && option
                .platforms
                .as_ref()
                .unwrap_or(&self.layers[&option.layer])
                .contains(&target.platform)
            && option
                .systems
                .as_ref()
                .is_none_or(|systems| systems.contains(&target.system))
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!(
                "Версия схемы {} не поддерживается",
                self.schema_version
            ));
        }
        validate_label(&self.title, "title")?;
        validate_label(&self.description, "description")?;
        if self.layers.is_empty() {
            return Err("Укажите хотя бы один слой".into());
        }
        for (layer, platforms) in &self.layers {
            if platforms.is_empty()
                || platforms.iter().collect::<BTreeSet<_>>().len() != platforms.len()
            {
                return Err(format!("Неверные платформы слоя {layer:?}"));
            }
            match layer {
                Layer::Nixos if platforms.as_slice() != [Platform::Linux] => {
                    return Err("Слой nixos поддерживает только Linux".into());
                }
                Layer::Darwin if platforms.as_slice() != [Platform::Darwin] => {
                    return Err("Слой darwin поддерживает только macOS".into());
                }
                _ => {}
            }
        }

        if let Some(systems) = &self.systems {
            validate_systems(systems, |platform| self.supports(platform))?;
        }

        let mut paths: BTreeSet<(Layer, &[String])> = BTreeSet::new();
        let mut keys = BTreeSet::new();
        for option in &self.options {
            validate_label(&option.title, "options.title")?;
            validate_label(&option.description, "options.description")?;
            if !self.layers.contains_key(&option.layer)
                || option.path.is_empty()
                || !option.path.iter().all(|segment| valid_segment(segment))
            {
                return Err(format!("Неверный путь параметра {:?}", option.path));
            }
            if let Some(platforms) = &option.platforms
                && (platforms.is_empty()
                    || platforms.iter().collect::<BTreeSet<_>>().len() != platforms.len()
                    || !platforms
                        .iter()
                        .all(|p| self.layers[&option.layer].contains(p)))
            {
                return Err(format!("Неверные платформы параметра {:?}", option.path));
            }
            let platforms = option
                .platforms
                .as_ref()
                .unwrap_or(&self.layers[&option.layer]);
            if let Some(systems) = &option.systems {
                validate_systems(systems, |platform| platforms.contains(&platform))
                    .map_err(|error| format!("{}: {:?}", error, option.path))?;
                if self.systems.as_ref().is_some_and(|module_systems| {
                    !systems.iter().all(|system| module_systems.contains(system))
                }) {
                    return Err(format!(
                        "Системы параметра {:?} выходят за пределы систем модуля",
                        option.path
                    ));
                }
            }
            if !paths.insert((option.layer, &option.path))
                || !keys.insert((option.layer, option.path.join(".")))
            {
                return Err(format!("Параметр {:?} указан дважды", option.path));
            }
            if let Some(choices) = &option.choices
                && (option.kind != OptionKind::String
                    || choices.is_empty()
                    || choices
                        .iter()
                        .any(|choice| choice.chars().any(char::is_control))
                    || choices.iter().collect::<BTreeSet<_>>().len() != choices.len())
            {
                return Err(format!(
                    "Неверный список допустимых значений параметра {:?}",
                    option.path
                ));
            }
            if option
                .default
                .as_ref()
                .is_some_and(|value| !option.accepts(value) || !safe_default(value))
            {
                return Err(format!(
                    "Недопустимое значение по умолчанию для параметра {:?}",
                    option.path
                ));
            }
            for (platform, value) in &option.defaults_by_platform {
                if !platforms.contains(platform) || !option.accepts(value) || !safe_default(value) {
                    return Err(format!(
                        "Недопустимое значение defaultsByPlatform для параметра {:?} на {platform:?}",
                        option.path
                    ));
                }
            }
        }
        let mut paths = paths.iter();
        if let Some(mut previous) = paths.next() {
            for path in paths {
                if previous.0 == path.0 && path.1.starts_with(previous.1) {
                    return Err(format!(
                        "Пути параметров {:?} и {:?} пересекаются",
                        previous.1, path.1
                    ));
                }
                previous = path;
            }
        }
        Ok(())
    }
}

fn validate_systems(systems: &[String], allows: impl Fn(Platform) -> bool) -> Result<(), String> {
    if systems.is_empty() || systems.iter().collect::<BTreeSet<_>>().len() != systems.len() {
        return Err("Список систем должен быть непустым и без повторов".into());
    }
    for system in systems {
        let platform = system.split_once('-').and_then(|(architecture, os)| {
            if architecture.is_empty()
                || !architecture
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return None;
            }
            match os {
                "linux" => Some(Platform::Linux),
                "darwin" => Some(Platform::Darwin),
                _ => None,
            }
        });
        if !platform.is_some_and(&allows) {
            return Err(format!("Недопустимая целевая система {system}"));
        }
    }
    Ok(())
}

fn validate_label(text: &str, field: &str) -> Result<(), String> {
    if text.trim().is_empty() || text.chars().any(char::is_control) {
        return Err(format!(
            "Поле {field} должно содержать непустой текст без управляющих символов"
        ));
    }
    Ok(())
}

fn safe_default(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.chars().any(char::is_control),
        Value::Array(items) => items.iter().all(safe_default),
        _ => true,
    }
}

fn valid_package_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'+'))
}

fn valid_segment(segment: &str) -> bool {
    let mut bytes = segment.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

pub fn validate_module_path(path: &str) -> Result<(), String> {
    if path.split('/').all(valid_segment) {
        Ok(())
    } else {
        Err(format!("Неверный относительный путь модуля: {path:?}"))
    }
}

pub fn validate_selection<'a>(
    source: &'a CatalogSource,
    paths: &[String],
) -> Result<Vec<&'a CatalogModule>, String> {
    let mut seen = BTreeSet::new();
    paths
        .iter()
        .map(|path| {
            validate_module_path(path)?;
            if !seen.insert(path) {
                return Err(format!("Модуль {path} выбран дважды"));
            }
            source
                .modules
                .iter()
                .find(|module| &module.path == path)
                .ok_or_else(|| format!("Модуль {path} отсутствует в каталоге"))
        })
        .collect()
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !metadata.is_file() || metadata.len() > MAX_JSON_SIZE {
        return Err(format!(
            "Ожидался обычный JSON-файл размером до 256 КиБ: {}",
            path.display()
        ));
    }
    let mut json = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_JSON_SIZE + 1).read_to_end(&mut json))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if json.len() as u64 > MAX_JSON_SIZE {
        return Err(format!("Слишком большой JSON-файл: {}", path.display()));
    }
    serde_json::from_slice(&json).map_err(|error| format!("{}: {error}", path.display()))
}

fn visit_directory(
    root: &Path,
    directory: &Path,
    modules: &mut Vec<CatalogModule>,
) -> Result<(), String> {
    for entry in
        fs::read_dir(directory).map_err(|error| format!("{}: {error}", directory.display()))?
    {
        let entry = entry.map_err(|error| format!("{}: {error}", directory.display()))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("{}: {error}", entry.path().display()))?;
        let path = entry.path();
        if entry.file_name() == "module.json" {
            let relative = directory
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| format!("Неверный каталог модуля: {}", directory.display()))?;
            validate_module_path(relative)?;
            let definition = directory.join("default.nix");
            let metadata = fs::symlink_metadata(&definition)
                .map_err(|error| format!("{}: {error}", definition.display()))?;
            if !metadata.is_file() {
                return Err(format!("Ожидался обычный файл: {}", definition.display()));
            }
            let manifest: Manifest = read_json(&path)?;
            manifest
                .validate()
                .map_err(|error| format!("{}: {error}", path.display()))?;
            modules.push(CatalogModule {
                path: relative.into(),
                manifest,
            });
        } else if file_type.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
            visit_directory(root, &path, modules)?;
        }
    }
    Ok(())
}

pub fn read_checkout(checkout: &Path) -> Result<Vec<CatalogModule>, String> {
    ensure_directory(checkout)?;
    let mut modules = Vec::new();
    visit_directory(checkout, checkout, &mut modules)?;
    modules.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    Ok(modules)
}

fn run_git<I, S>(directory: &Path, arguments: I, local_transport: bool) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut arguments = arguments.into_iter().peekable();
    let mut command = Command::new("git");
    // Fetch may use a configured credential helper. A checkout needs no
    // system or global configuration and must avoid running smudge filters.
    if !arguments
        .peek()
        .is_some_and(|argument| matches!(argument.as_ref().to_str(), Some("fetch" | "ls-remote")))
    {
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1");
    }
    if arguments
        .peek()
        .is_some_and(|argument| argument.as_ref() == "status")
    {
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "protocol.ssh.allow=always",
            "-c",
            if local_transport {
                "protocol.file.allow=always"
            } else {
                "protocol.file.allow=never"
            },
        ])
        .args(arguments);

    let mut output = crate::read_command::output(&mut command);
    if output
        .as_ref()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        output = crate::read_command::output(&mut git_shell(&command));
    }
    let output = output.map_err(|error| format!("Не удалось запустить Git: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("Git завершился с ошибкой: {}", detail.trim()));
    }
    String::from_utf8(output.stdout).map_err(|_| "Git вернул данные вне UTF-8".into())
}

fn git_shell(git: &Command) -> Command {
    let package = if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        "github:NixOS/nixpkgs/nixpkgs-26.05-darwin#git"
    } else {
        "github:NixOS/nixpkgs/nixos-unstable#git"
    };
    let mut shell = Command::new("nix");
    if !crate::read_command::network_allowed() {
        shell.arg("--offline");
    }
    shell.args([
        "--extra-experimental-features",
        "nix-command flakes",
        "shell",
        package,
        "--command",
        "git",
    ]);
    shell.args(git.get_args());
    for (key, value) in git.get_envs() {
        match value {
            Some(value) => shell.env(key, value),
            None => shell.env_remove(key),
        };
    }
    shell
}

fn is_commit_id(reference: &str) -> bool {
    matches!(reference.len(), 40 | 64) && reference.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn reference_selector(reference: &str, directory: &Path) -> Result<String, String> {
    if reference.is_empty() || reference == "HEAD" || is_commit_id(reference) {
        return Ok(if reference.is_empty() {
            "HEAD".into()
        } else {
            reference.into()
        });
    }
    if reference.starts_with('-')
        || reference.starts_with("refs/")
            && !reference.starts_with("refs/heads/")
            && !reference.starts_with("refs/tags/")
    {
        return Err(format!("Неверная ветка или ссылка Git: {reference:?}"));
    }
    let selector = if reference.starts_with("refs/") {
        reference.into()
    } else {
        format!("refs/heads/{reference}")
    };
    run_git(directory, ["check-ref-format", &selector], false)
        .map_err(|_| format!("Неверная ветка или ссылка Git: {reference:?}"))?;
    Ok(selector)
}

fn commit_at(checkout: &Path, reference: &str) -> Result<String, String> {
    let result = run_git(
        checkout,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ],
        false,
    )?;
    let revision = result.trim();
    if !is_commit_id(revision) {
        return Err(format!(
            "Git не вернул идентификатор коммита для {reference}"
        ));
    }
    Ok(revision.into())
}

fn valid_host(host: &str) -> bool {
    valid_segment(host) && !host.starts_with('-')
}

fn valid_authority(authority: &str) -> bool {
    let host_port = if let Some((user, tail)) = authority.rsplit_once('@') {
        if !valid_segment(user) || user.starts_with('-') {
            return false;
        }
        tail
    } else {
        authority
    };

    let port = if let Some(ipv6) = host_port.strip_prefix('[') {
        let Some((host, suffix)) = ipv6.split_once(']') else {
            return false;
        };
        if host.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        suffix
    } else {
        let host = host_port.split(':').next().unwrap_or_default();
        if !valid_host(host) {
            return false;
        }
        &host_port[host.len()..]
    };
    port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|port| port.parse::<u16>().is_ok_and(|port| port > 0))
}

fn remote_url(repository: &str) -> Result<String, String> {
    if repository
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("URL репозитория содержит пробельный или управляющий символ".into());
    }
    if let Some(url) = repository
        .strip_prefix("https://")
        .or_else(|| repository.strip_prefix("ssh://"))
    {
        if url
            .split_once('/')
            .is_some_and(|(authority, path)| !path.is_empty() && valid_authority(authority))
        {
            return Ok(repository.into());
        }
    } else if let Some((host, path)) = repository.split_once(':')
        && host.split_once('@').is_some_and(|(user, host)| {
            valid_segment(user) && !user.starts_with('-') && valid_host(host)
        })
        && !path.trim_matches('/').is_empty()
    {
        return Ok(format!("ssh://{host}/{}", path.trim_start_matches('/')));
    }
    Err("Укажите локальный Git-репозиторий или URL HTTPS/SSH".into())
}

fn checkout_path(path: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let prefix = run_git(&canonical, ["rev-parse", "--show-prefix"], false)?;
    let worktree = run_git(&canonical, ["rev-parse", "--is-inside-work-tree"], false)?;
    if !prefix.trim().is_empty() || worktree.trim() != "true" {
        return Err(format!(
            "Укажите корень Git-репозитория: {}",
            path.display()
        ));
    }
    Ok(canonical)
}

fn local_update_branch(spec: &SourceSpec) -> Option<(PathBuf, String)> {
    let candidate = Path::new(&spec.repository);
    if spec.mode != SourceMode::Local || !candidate.join(".git").exists() {
        return None;
    }

    let checkout = checkout_path(candidate).ok()?;
    let branch = run_git(&checkout, ["symbolic-ref", "--quiet", "HEAD"], false)
        .ok()?
        .trim_end()
        .to_owned();
    let selector = reference_selector(&spec.reference, &checkout).ok()?;
    if !branch.starts_with("refs/heads/") || (selector != "HEAD" && selector != branch) {
        return None;
    }

    Some((checkout, branch))
}

fn branch_upstream(checkout: &Path, branch: &str) -> Option<Upstream> {
    let output = run_git(
        checkout,
        [
            "for-each-ref",
            "--format=%(upstream)%09%(upstream:remotename)%09%(upstream:remoteref)",
            "--",
            branch,
        ],
        false,
    )
    .ok()?;
    let (tracking_ref, remote) = output.strip_suffix('\n')?.split_once('\t')?;
    let (remote, remote_ref) = remote.split_once('\t')?;
    let expected_prefix = if remote == "." {
        "refs/heads/"
    } else {
        "refs/remotes/"
    };
    if !tracking_ref.starts_with(expected_prefix)
        || remote.is_empty()
        || !remote_ref.starts_with("refs/heads/")
    {
        return None;
    }

    Some(Upstream {
        tracking_ref: tracking_ref.into(),
        remote: remote.into(),
        remote_ref: remote_ref.into(),
    })
}

fn clean_local_checkout(checkout: &Path) -> Result<(), String> {
    let git_dir = run_git(checkout, ["rev-parse", "--absolute-git-dir"], false)?;
    let git_dir = Path::new(git_dir.strip_suffix('\n').unwrap_or(&git_dir));
    for state in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
    ] {
        if git_dir
            .join(state)
            .try_exists()
            .map_err(|error| error.to_string())?
        {
            return Err("A Git operation is in progress.".into());
        }
    }

    let status = run_git(
        checkout,
        [
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
        false,
    )?;
    if !status.is_empty() {
        return Err("The repository has local changes or untracked files.".into());
    }
    Ok(())
}

pub fn check_local_update(spec: &SourceSpec) -> Option<LocalUpdateStatus> {
    let (checkout, branch) = local_update_branch(spec)?;
    let upstream = branch_upstream(&checkout, &branch)?;
    if upstream.remote != "." {
        // Fetch follows symbolic destinations, even when the destination name
        // looks like a remote-tracking ref.
        if !crate::read_command::network_allowed()
            || run_git(
                &checkout,
                ["symbolic-ref", "--quiet", &upstream.tracking_ref],
                false,
            )
            .is_ok()
        {
            return None;
        }
        run_git(
            &checkout,
            [
                "fetch",
                "--quiet",
                "--no-all",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-prune",
                "--no-prune-tags",
                "--no-auto-gc",
                "--no-write-commit-graph",
                "--no-write-fetch-head",
                "--refmap=",
                "--",
                &upstream.remote,
                &format!("+{}:{}", upstream.remote_ref, upstream.tracking_ref),
            ],
            true,
        )
        .ok()?;
    }

    let current_branch = run_git(&checkout, ["symbolic-ref", "--quiet", "HEAD"], false).ok()?;
    if current_branch.trim_end() != branch {
        return None;
    }
    let head = commit_at(&checkout, &branch).ok()?;
    let target = commit_at(&checkout, &upstream.tracking_ref).ok()?;
    let counts = run_git(
        &checkout,
        [
            "rev-list",
            "--left-right",
            "--count",
            &format!("{head}...{target}"),
        ],
        false,
    )
    .ok()?;
    let (ahead, behind) = counts.trim_end().split_once('\t')?;
    let commits = behind.parse::<u64>().ok()?;
    if commits == 0 {
        return None;
    }
    if ahead != "0" {
        return Some(LocalUpdateStatus::Blocked(
            "The local branch has diverged from its upstream.".into(),
        ));
    }
    if let Err(reason) = clean_local_checkout(&checkout) {
        return Some(LocalUpdateStatus::Blocked(reason));
    }

    Some(LocalUpdateStatus::Available(LocalUpdate {
        commits,
        checkout,
        branch,
        head,
        upstream,
        target,
    }))
}

pub fn apply_local_update(spec: &SourceSpec, update: &LocalUpdate) -> Result<(), String> {
    let stale = || "The branch or its upstream changed. Refresh the catalog to check again.";
    let (checkout, branch) = local_update_branch(spec).ok_or_else(stale)?;
    if checkout != update.checkout
        || branch != update.branch
        || branch_upstream(&checkout, &branch).as_ref() != Some(&update.upstream)
        || commit_at(&checkout, "HEAD")? != update.head
        || commit_at(&checkout, &update.upstream.tracking_ref)? != update.target
    {
        return Err(stale().into());
    }
    clean_local_checkout(&checkout)?;
    run_git(
        &checkout,
        [
            "-c",
            "submodule.recurse=false",
            "merge",
            "--quiet",
            "--ff-only",
            "--no-squash",
            "--no-autostash",
            "--no-overwrite-ignore",
            "--",
            &update.target,
        ],
        false,
    )?;
    Ok(())
}

fn cache_id(spec: &SourceSpec, local_revision: Option<&str>) -> String {
    let mut hasher = DefaultHasher::new();
    (spec, local_revision).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

fn remote_head_path(cache: &Path, spec: &SourceSpec) -> PathBuf {
    cache.join(format!("{}.head", cache_id(spec, None)))
}

fn ensure_directory(path: &Path) -> Result<(), String> {
    if !fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(format!("Ожидался обычный каталог: {}", path.display()));
    }
    Ok(())
}

fn prepare_cache(
    staging: &Path,
    spec: &SourceSpec,
    selector: &str,
    repository: &str,
    local: bool,
) -> Result<(), String> {
    let checkout = staging.join("checkout");
    fs::create_dir(&checkout).map_err(|error| format!("{}: {error}", checkout.display()))?;
    run_git(&checkout, ["init", "--quiet", "--template="], false)?;
    run_git(
        &checkout,
        [
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            repository,
            selector,
        ],
        local,
    )?;
    let revision = commit_at(&checkout, "FETCH_HEAD")?;
    run_git(
        &checkout,
        ["checkout", "--quiet", "--detach", &revision],
        false,
    )?;
    let record = CacheRecord {
        spec: spec.clone(),
        revision,
    };
    let json = serde_json::to_vec(&record).map_err(|error| error.to_string())?;
    let record_path = staging.join("source.json");
    fs::write(&record_path, json).map_err(|error| format!("{}: {error}", record_path.display()))
}

fn cached_checkout(
    spec: &SourceSpec,
    cache: &Path,
    selector: &str,
    repository: &str,
    local_revision: Option<&str>,
    allow_fetch: bool,
) -> Result<(PathBuf, String), String> {
    fs::create_dir_all(cache).map_err(|error| format!("{}: {error}", cache.display()))?;
    ensure_directory(cache)?;
    let cache = cache
        .canonicalize()
        .map_err(|error| format!("{}: {error}", cache.display()))?;
    let expected = cache.join(cache_id(spec, local_revision));
    // Older selectors may save a branch's resolved commit while the cache
    // still uses the branch key. Reuse it only when origin and commit agree.
    let entry = if !expected.exists() && local_revision.is_none() && is_commit_id(selector) {
        fs::read_dir(&cache)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|entry| {
                entry
                    .file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| {
                        name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            })
            .filter(|entry| fs::symlink_metadata(entry).is_ok_and(|metadata| metadata.is_dir()))
            .find(|entry| {
                read_json::<CacheRecord>(&entry.join("source.json")).is_ok_and(|record| {
                    record.spec.repository == spec.repository
                        && record.spec.mode == spec.mode
                        && record.revision.eq_ignore_ascii_case(selector)
                })
            })
            .unwrap_or(expected)
    } else {
        expected
    };
    let exists = match entry.symlink_metadata() {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("{}: {error}", entry.display())),
    };
    if !exists {
        if !allow_fetch {
            return Err(format!(
                "{} at {} is not cached. Choose Refresh catalog to fetch it.",
                spec.repository, spec.reference
            ));
        }
        let sequence = NEXT_CHECKOUT.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let staging = cache.join(format!(
            ".checkout-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&staging).map_err(|error| format!("{}: {error}", staging.display()))?;
        let prepared = prepare_cache(
            &staging,
            spec,
            selector,
            repository,
            local_revision.is_some(),
        );
        let result = prepared.and_then(|()| match fs::rename(&staging, &entry) {
            Ok(()) => Ok(()),
            Err(_) if entry.is_dir() => Ok(()),
            Err(error) => Err(format!("{}: {error}", entry.display())),
        });
        if staging.is_dir() {
            let _ = fs::remove_dir_all(&staging);
        }
        result?;
    }
    ensure_directory(&entry)?;
    let record: CacheRecord = read_json(&entry.join("source.json"))?;
    let fixed_revision = is_commit_id(selector);
    let matching_pin = record.revision.eq_ignore_ascii_case(selector)
        && record.spec.repository == spec.repository
        && record.spec.mode == spec.mode;
    if !is_commit_id(&record.revision)
        || if fixed_revision {
            !matching_pin
        } else {
            &record.spec != spec
        }
    {
        return Err(format!("Запись кеша повреждена: {}", entry.display()));
    }
    let checkout = entry.join("checkout");
    ensure_directory(&checkout)?;
    if spec.mode == SourceMode::Pinned {
        let status = run_git(
            &checkout,
            [
                "status",
                "--porcelain",
                "--untracked-files=all",
                "--ignored=matching",
                "--ignore-submodules=all",
            ],
            false,
        )?;
        if !status.is_empty() || commit_at(&checkout, "HEAD")? != record.revision {
            return Err(format!(
                "Закреплённая копия содержит локальные изменения: {}",
                checkout.display()
            ));
        }
    }
    Ok((checkout, record.revision))
}

/// Resolve moving remote references on an explicit refresh. Existing cached
/// checkouts stay at their original commits for running configurations.
pub fn discover_updated(spec: &SourceSpec, cache: &Path) -> Result<CatalogSource, String> {
    if Path::new(&spec.repository).exists() || is_commit_id(&spec.reference) {
        return discover(spec, cache);
    }
    let current = std::env::current_dir().map_err(|e| e.to_string())?;
    let selector = reference_selector(&spec.reference, &current)?;
    let url = remote_url(&spec.repository)?;
    let peeled = format!("{selector}^{{}}");
    let output = run_git(
        &current,
        ["ls-remote", "--exit-code", "--", &url, &selector, &peeled],
        false,
    )?;
    let refs: BTreeMap<_, _> = output
        .lines()
        .filter_map(|line| line.split_once('\t').map(|(rev, name)| (name, rev)))
        .collect();
    let rev = refs
        .get(peeled.as_str())
        .or_else(|| refs.get(selector.as_str()))
        .filter(|rev| is_commit_id(rev))
        .ok_or_else(|| format!("Git reference {selector} was not found"))?;
    let pinned = SourceSpec {
        repository: url,
        reference: (*rev).to_string(),
        mode: spec.mode,
    };
    let mut source = discover(&pinned, cache)?;
    source.spec.reference.clone_from(&spec.reference);
    if source.spec.follows_remote_head() {
        crate::config::atomic(&remote_head_path(cache, &source.spec), rev.as_bytes())?;
    }
    Ok(source)
}

pub fn discover(spec: &SourceSpec, cache: &Path) -> Result<CatalogSource, String> {
    discover_with_network(spec, cache, true)
}

pub fn discover_cached(spec: &SourceSpec, cache: &Path) -> Result<CatalogSource, String> {
    discover_with_network(spec, cache, false)
}

fn discover_with_network(
    spec: &SourceSpec,
    cache: &Path,
    allow_fetch: bool,
) -> Result<CatalogSource, String> {
    let mut spec = spec.clone();
    let candidate = Path::new(&spec.repository);
    if candidate.is_absolute() && !candidate.exists() {
        return Err(format!(
            "Catalog directory is missing: {}",
            candidate.display()
        ));
    }
    if candidate.exists() && spec.mode == SourceMode::Local && !candidate.join(".git").exists() {
        if !matches!(spec.reference.as_str(), "" | "HEAD") {
            return Err(format!(
                "A plain catalog directory has no Git references: {}",
                candidate.display()
            ));
        }
        let checkout = candidate
            .canonicalize()
            .map_err(|error| format!("{}: {error}", candidate.display()))?;
        spec.repository = checkout
            .to_str()
            .ok_or("Catalog path must be UTF-8")?
            .into();
        return Ok(CatalogSource {
            spec,
            modules: read_checkout(&checkout)?,
            checkout,
            revision: None,
        });
    }
    let current = std::env::current_dir().map_err(|error| error.to_string())?;
    let selector = reference_selector(&spec.reference, &current)?;
    let (checkout, revision) = if candidate.exists() {
        if spec.mode == SourceMode::Pinned {
            return Err("Для закреплённого источника необходим удалённый URL Git".into());
        }
        let checkout = checkout_path(candidate)?;
        spec.repository = checkout
            .to_str()
            .ok_or("Путь к Git-репозиторию должен быть в UTF-8")?
            .into();
        let head =
            run_git(&checkout, ["symbolic-ref", "--quiet", "HEAD"], false).unwrap_or_default();
        let revision = commit_at(&checkout, &selector)?;
        if selector == "HEAD" || head.trim() == selector {
            (checkout, revision)
        } else {
            cached_checkout(
                &spec,
                cache,
                &revision,
                &spec.repository,
                Some(&revision),
                true,
            )?
        }
    } else {
        spec.repository = remote_url(&spec.repository)?;
        let cached_head = if spec.follows_remote_head() {
            let path = remote_head_path(cache, &spec);
            match fs::read_to_string(&path) {
                Ok(revision) if is_commit_id(&revision) => Some(SourceSpec {
                    reference: revision,
                    ..spec.clone()
                }),
                Ok(_) => return Err(format!("Invalid cached remote HEAD at {}", path.display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(format!("Reading {}: {error}", path.display())),
            }
        } else {
            None
        };
        let checkout_spec = cached_head.as_ref().unwrap_or(&spec);
        let checkout_ref = cached_head
            .as_ref()
            .map_or(selector.as_str(), |head| head.reference.as_str());
        cached_checkout(
            checkout_spec,
            cache,
            checkout_ref,
            &spec.repository,
            None,
            allow_fetch,
        )?
    };

    let modules = read_checkout(&checkout)?;
    Ok(CatalogSource {
        spec,
        checkout,
        revision: Some(revision),
        modules,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let suffix = NEXT_CHECKOUT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "nixos-catalog-{}-{timestamp}-{suffix}",
                std::process::id()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }

        fn repository(&self, name: &str) -> PathBuf {
            let repository = self.0.join(name);
            fs::create_dir(&repository).unwrap();
            run_git(
                &repository,
                ["init", "--quiet", "--template=", "--initial-branch=main"],
                false,
            )
            .unwrap();
            repository
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const MANIFEST: &str = r#"{
        "schemaVersion": 1,
        "title": "Оконный менеджер",
        "description": "Графическая сессия",
        "layers": {"nixos": ["linux"], "home": ["linux", "darwin"]},
        "options": [{
            "layer": "nixos", "path": ["components", "wm", "packages"],
            "title": "Пакеты", "description": "Список пакетов",
            "type": "packages", "default": ["nerd-fonts.jetbrains-mono"]
        }]
    }"#;

    fn write_module(repository: &Path, module: &str, text: &str) {
        let component = repository.join(module);
        fs::create_dir_all(&component).unwrap();
        fs::write(component.join("module.json"), text).unwrap();
        fs::write(
            component.join("default.nix"),
            r#"throw "catalog must not evaluate this""#,
        )
        .unwrap();
    }

    fn commit(repository: &Path) -> String {
        run_git(repository, ["add", "--all"], false).unwrap();
        run_git(
            repository,
            [
                "-c",
                "user.name=Catalog Test",
                "-c",
                "user.email=catalog@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "--message",
                "Fixture",
            ],
            false,
        )
        .unwrap();
        commit_at(repository, "HEAD").unwrap()
    }

    fn local_source(repository: &Path, reference: &str) -> SourceSpec {
        SourceSpec {
            repository: repository.to_str().unwrap().into(),
            reference: reference.into(),
            mode: SourceMode::Local,
        }
    }

    fn tracking_checkout(fixture: &Fixture) -> (PathBuf, PathBuf, String) {
        let upstream = fixture.repository("upstream");
        write_module(&upstream, "original", MANIFEST);
        let initial = commit(&upstream);
        let checkout = fixture.0.join("checkout");
        run_git(
            &fixture.0,
            [
                "clone",
                "--quiet",
                "--origin",
                "upstream",
                upstream.to_str().unwrap(),
                checkout.to_str().unwrap(),
            ],
            true,
        )
        .unwrap();
        (upstream, checkout, initial)
    }

    fn available_update(spec: &SourceSpec) -> LocalUpdate {
        match check_local_update(spec) {
            Some(LocalUpdateStatus::Available(update)) => update,
            result => panic!("expected a local update, got {result:?}"),
        }
    }

    #[test]
    fn fetches_only_the_tracked_branch_and_fast_forwards_on_request() {
        let fixture = Fixture::new();
        let (upstream, checkout, initial) = tracking_checkout(&fixture);
        let spec = local_source(&checkout, "refs/heads/main");
        assert!(check_local_update(&spec).is_none());

        write_module(&upstream, "added", MANIFEST);
        let target = commit(&upstream);
        run_git(&upstream, ["tag", "unrelated-tag"], false).unwrap();
        run_git(&upstream, ["branch", "unrelated-branch"], false).unwrap();
        run_git(
            &checkout,
            ["config", "branch.main.mergeOptions", "--squash"],
            false,
        )
        .unwrap();

        let update = available_update(&spec);
        assert_eq!(update.commits, 1);
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), initial);
        assert!(!checkout.join("added").exists());
        assert!(commit_at(&checkout, "refs/tags/unrelated-tag").is_err());
        assert!(commit_at(&checkout, "refs/remotes/upstream/unrelated-branch").is_err());

        // Applying contacts no remote, even though it would now fail to fetch.
        fs::rename(&upstream, fixture.0.join("unavailable")).unwrap();
        apply_local_update(&spec, &update).unwrap();
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), target);
        assert!(checkout.join("added/module.json").is_file());
    }

    #[test]
    fn blocks_dirty_and_diverged_branches_and_rechecks_offered_updates() {
        let fixture = Fixture::new();
        let (upstream, checkout, initial) = tracking_checkout(&fixture);
        let spec = local_source(&checkout, "HEAD");
        write_module(&upstream, "upstream-module", MANIFEST);
        commit(&upstream);
        let update = available_update(&spec);

        write_module(&checkout, "local-module", MANIFEST);
        assert!(matches!(
            check_local_update(&spec),
            Some(LocalUpdateStatus::Blocked(reason)) if reason.contains("local changes")
        ));
        assert!(apply_local_update(&spec, &update).is_err());
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), initial);

        let local = commit(&checkout);
        assert!(matches!(
            check_local_update(&spec),
            Some(LocalUpdateStatus::Blocked(reason)) if reason.contains("diverged")
        ));
        assert!(apply_local_update(&spec, &update).is_err());
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), local);
    }

    #[test]
    fn rejects_an_offer_after_the_tracking_ref_changes() {
        let fixture = Fixture::new();
        let (upstream, checkout, initial) = tracking_checkout(&fixture);
        let spec = local_source(&checkout, "");
        write_module(&upstream, "first", MANIFEST);
        commit(&upstream);
        let stale = available_update(&spec);
        write_module(&upstream, "second", MANIFEST);
        let latest = commit(&upstream);
        let current = available_update(&spec);

        assert!(apply_local_update(&spec, &stale).is_err());
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), initial);
        apply_local_update(&spec, &current).unwrap();
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), latest);
        assert!(check_local_update(&spec).is_none());
        write_module(&checkout, "local-module", MANIFEST);
        let local = commit(&checkout);
        assert!(check_local_update(&spec).is_none());
        assert_eq!(commit_at(&checkout, "HEAD").unwrap(), local);
    }

    #[test]
    fn skips_sources_that_do_not_follow_the_checked_out_branch() {
        let fixture = Fixture::new();
        let (upstream, checkout, initial) = tracking_checkout(&fixture);
        write_module(&upstream, "added", MANIFEST);
        commit(&upstream);
        run_git(&checkout, ["tag", "original"], false).unwrap();
        run_git(&checkout, ["branch", "other"], false).unwrap();

        let mut pinned = local_source(&checkout, "HEAD");
        pinned.mode = SourceMode::Pinned;
        for spec in [
            pinned,
            local_source(&checkout, &initial),
            local_source(&checkout, "refs/tags/original"),
            local_source(&checkout, "other"),
            local_source(&checkout.join("original"), "HEAD"),
            local_source(&upstream, "HEAD"),
        ] {
            assert!(check_local_update(&spec).is_none(), "{spec:?}");
        }
        assert_eq!(
            commit_at(&checkout, "refs/remotes/upstream/main").unwrap(),
            initial
        );

        run_git(
            &checkout,
            [
                "symbolic-ref",
                "refs/remotes/upstream/main",
                "refs/heads/other",
            ],
            false,
        )
        .unwrap();
        assert!(check_local_update(&local_source(&checkout, "HEAD")).is_none());
        assert_eq!(commit_at(&checkout, "refs/heads/other").unwrap(), initial);
    }

    #[test]
    fn discovers_multiple_checkouts_without_evaluating_nix() {
        let fixture = Fixture::new();
        let a = fixture.repository("a");
        let b = fixture.repository("b");
        write_module(&a, "WM-DE/drift", MANIFEST);
        write_module(&b, "other", MANIFEST);
        let first_revision = commit(&a);
        let second_revision = commit(&b);
        let cache = fixture.0.join("cache");
        let first = discover(&local_source(&a, "main"), &cache).unwrap();
        let second = discover(&local_source(&b, "HEAD"), &cache).unwrap();
        assert_eq!(first.modules[0].path, "WM-DE/drift");
        assert_eq!(second.modules[0].path, "other");
        assert_eq!(first.revision.as_deref(), Some(first_revision.as_str()));
        assert_eq!(second.revision.as_deref(), Some(second_revision.as_str()));
        assert!(first.modules[0].manifest.supports(Platform::Darwin));
        assert_eq!(
            validate_selection(&first, &["WM-DE/drift".into()])
                .unwrap()
                .len(),
            1
        );
        assert!(validate_selection(&first, &["WM-DE/drift".into(), "WM-DE/drift".into()]).is_err());
        assert!(validate_selection(&first, &["other".into()]).is_err());
        assert!(validate_selection(&first, &["../other".into()]).is_err());
    }

    #[test]
    fn uses_dirty_current_checkout_but_pins_other_refs() {
        let fixture = Fixture::new();
        let repository = fixture.repository("repo");
        let cache = fixture.0.join("cache");
        write_module(&repository, "original", MANIFEST);
        let original = commit(&repository);
        run_git(&repository, ["branch", "other"], false).unwrap();
        write_module(&repository, "dirty", MANIFEST);

        let current = discover(&local_source(&repository, "main"), &cache).unwrap();
        assert_eq!(current.modules.len(), 2);
        assert!(!cache.exists());

        for reference in ["other", original.as_str()] {
            let snapshot = discover(&local_source(&repository, reference), &cache).unwrap();
            assert_ne!(snapshot.checkout, current.checkout);
            assert_eq!(snapshot.revision.as_deref(), Some(original.as_str()));
            assert_eq!(snapshot.modules.len(), 1);
            let reused = discover(&local_source(&repository, reference), &cache).unwrap();
            assert_eq!(reused.checkout, snapshot.checkout);
        }

        assert!(discover(&local_source(&repository, "missing"), &cache).is_err());
        assert!(discover(&local_source(&repository, "main~1"), &cache).is_err());
        assert!(discover(&local_source(&repository, "--config"), &cache).is_err());
    }

    #[test]
    fn rejects_dirty_pin_and_detects_missing_fetched_ref() {
        let fixture = Fixture::new();
        let repository = fixture.repository("repo");
        let cache = fixture.0.join("cache");
        write_module(&repository, "original", MANIFEST);
        let revision = commit(&repository);
        let spec = SourceSpec {
            repository: "https://example.invalid/modules.git".into(),
            reference: revision.clone(),
            mode: SourceMode::Pinned,
        };
        let transport = repository.to_str().unwrap();
        assert!(
            cached_checkout(
                &spec,
                &cache,
                "refs/heads/missing",
                transport,
                Some(&revision),
                true
            )
            .is_err()
        );
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);

        // Exercise the same checkout flow without a network dependency.
        let (checkout, pinned) =
            cached_checkout(&spec, &cache, &revision, transport, Some(&revision), true).unwrap();
        assert_eq!(pinned, revision);
        write_module(&checkout, "dirty", MANIFEST);
        assert!(
            cached_checkout(&spec, &cache, &revision, transport, Some(&revision), true).is_err()
        );

        let mut unsupported = local_source(&repository, "HEAD");
        unsupported.mode = SourceMode::Pinned;
        assert!(discover(&unsupported, &cache).is_err());
    }

    #[test]
    fn remote_head_reopens_the_last_refreshed_snapshot() {
        let fixture = Fixture::new();
        let repository = fixture.repository("repo");
        let cache = fixture.0.join("cache");
        let spec = SourceSpec {
            repository: "https://example.invalid/modules.git".into(),
            reference: "HEAD".into(),
            mode: SourceMode::Pinned,
        };
        for module in ["original", "added"] {
            write_module(&repository, module, MANIFEST);
            let revision = commit(&repository);
            let pin = SourceSpec {
                reference: revision.clone(),
                ..spec.clone()
            };
            let (checkout, _) = cached_checkout(
                &pin,
                &cache,
                &revision,
                repository.to_str().unwrap(),
                Some(&revision),
                true,
            )
            .unwrap();
            crate::config::atomic(&remote_head_path(&cache, &spec), revision.as_bytes()).unwrap();
            let reopened = discover_cached(&spec, &cache).unwrap();
            assert_eq!(reopened.spec, spec);
            assert_eq!(reopened.checkout, checkout);
            assert_eq!(reopened.revision, Some(revision));
            assert!(reopened.modules.iter().any(|entry| entry.path == module));
        }
    }

    #[test]
    fn validates_manifest_and_transport() {
        let fixture = Fixture::new();
        for (valid, manifest) in [
            (true, MANIFEST.into()),
            (
                false,
                MANIFEST.replace(r#""schemaVersion": 1"#, r#""schemaVersion": 3"#),
            ),
            (
                false,
                MANIFEST.replace(
                    r#""layers": {"nixos": ["linux"]"#,
                    r#""layers": {"nixos": ["darwin"]"#,
                ),
            ),
            (
                false,
                MANIFEST.replace(
                    r#""default": ["nerd-fonts.jetbrains-mono"]"#,
                    r#""default": ["../package"]"#,
                ),
            ),
            (false, MANIFEST.replace(r#""packages"],"#, r#"".."],"#)),
            (
                false,
                MANIFEST.replace(r#""type": "packages""#, r#""type": "script""#),
            ),
        ] {
            write_module(&fixture.0, "wm", &manifest);
            assert_eq!(read_checkout(&fixture.0).is_ok(), valid);
        }
        assert_eq!(
            remote_url("git@example.org:owner/repo").unwrap(),
            "ssh://git@example.org/owner/repo"
        );
        assert!(remote_url("ssh://git@[::1]:2222/repo").is_ok());
        assert!(remote_url("https://example.org/owner/repo").is_ok());
        for invalid in [
            "ext::helper",
            "file:///etc",
            "-x",
            "ssh://user@-oProxyCommand=whoami/repo",
            "ssh://example.org:0/repo",
        ] {
            assert!(remote_url(invalid).is_err());
        }
        for invalid in ["", "/abc", "ab//cd", "ab/..", "abc/.", "abc/hello world"] {
            assert!(validate_module_path(invalid).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_module_files_and_ignores_symlinked_directories() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let repository = fixture.repository("repo");
        write_module(&fixture.0, "outside", MANIFEST);
        symlink(fixture.0.join("outside"), repository.join("outside")).unwrap();
        assert!(read_checkout(&repository).unwrap().is_empty());

        write_module(&repository, "inside", MANIFEST);
        let definition = repository.join("inside/default.nix");
        fs::remove_file(&definition).unwrap();
        symlink(fixture.0.join("outside/default.nix"), &definition).unwrap();
        assert!(read_checkout(&repository).is_err());

        fs::remove_file(&definition).unwrap();
        fs::write(&definition, "{}").unwrap();
        let manifest = repository.join("inside/module.json");
        fs::remove_file(&manifest).unwrap();
        symlink(fixture.0.join("outside/module.json"), &manifest).unwrap();
        assert!(read_checkout(&repository).is_err());
    }

    #[test]
    fn offline_pin_checks_revision_and_origin_when_reusing_branch_cache() {
        let fixture = Fixture::new();
        let repository = fixture.repository("repo");
        write_module(&repository, "demo", MANIFEST);
        let revision = commit(&repository);
        let cache = fixture.0.join("cache");
        let branch = SourceSpec {
            repository: "https://example.invalid/catalog.git".into(),
            reference: "main".into(),
            mode: SourceMode::Pinned,
        };
        let (checkout, _) = cached_checkout(
            &branch,
            &cache,
            "refs/heads/main",
            repository.to_str().unwrap(),
            Some(&revision),
            true,
        )
        .unwrap();
        let pinned = SourceSpec {
            reference: revision.clone(),
            ..branch
        };
        assert_eq!(discover_cached(&pinned, &cache).unwrap().checkout, checkout);

        let foreign = SourceSpec {
            repository: "https://another.invalid/catalog.git".into(),
            ..pinned.clone()
        };
        assert!(
            discover_cached(&foreign, &cache)
                .unwrap_err()
                .contains("not cached")
        );

        let entry = cache.join(cache_id(&pinned, None));
        fs::create_dir(&entry).unwrap();
        let record = CacheRecord {
            spec: pinned.clone(),
            revision: if revision == "0".repeat(40) {
                "1".repeat(40)
            } else {
                "0".repeat(40)
            },
        };
        fs::write(
            entry.join("source.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        assert!(
            discover_cached(&pinned, &cache)
                .unwrap_err()
                .contains("Запись кеша повреждена")
        );
    }

    #[test]
    fn systems_narrow_layer_platforms_for_modules_and_options() {
        use serde_json::json;

        let json = json!({
            "schemaVersion": 1, "title": "Tools", "description": "Architecture-specific tools",
            "layers": {"darwin": ["darwin"], "home": ["linux", "darwin"]},
            "systems": ["aarch64-darwin", "x86_64-darwin"],
            "options": [{"layer": "home", "path": ["example", "codex"], "type": "bool",
                "title": "Codex", "description": "Restrict availability", "systems": ["aarch64-darwin"]}]
        });
        let manifest: Manifest = serde_json::from_value(json.clone()).unwrap();
        manifest.validate().unwrap();
        let option = &manifest.options[0];
        let arm = Target::new(Platform::Darwin, "aarch64");
        let intel = Target::new(Platform::Darwin, "x86_64");
        assert!(manifest.option_available_on(option, &arm));
        assert!(manifest.available_on(&intel));
        assert!(!manifest.option_available_on(option, &intel));
        assert!(!manifest.available_on(&Target::new(Platform::Linux, "aarch64")));

        for systems in [
            json!([]),
            json!(["x86_64-bsd"]),
            json!(["aarch64-darwin", "aarch64-darwin"]),
        ] {
            let mut invalid = json.clone();
            invalid["systems"] = systems;
            assert!(
                serde_json::from_value::<Manifest>(invalid)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut invalid = json;
        invalid["options"][0]["systems"] = json!(["aarch64-linux"]);
        assert!(
            serde_json::from_value::<Manifest>(invalid)
                .unwrap()
                .validate()
                .is_err()
        );
    }

    #[test]
    fn string_choices_validate_type_values_and_defaults() {
        let manifest_with_option = |kind, choices, default| {
            serde_json::from_value::<Manifest>(serde_json::json!({
                "schemaVersion": 1,
                "title": "Example",
                "description": "Example themes",
                "layers": {"home": ["linux"]},
                "options": [{"layer": "home", "path": ["appearance", "theme"],
                    "title": "Theme", "description": "Color scheme", "type": kind,
                    "choices": choices, "default": default}]
            }))
        };
        use serde_json::json;
        let manifest =
            manifest_with_option("string", json!(["nord", "light", ""]), json!("nord")).unwrap();
        manifest.validate().unwrap();
        let option = &manifest.options[0];
        assert!(option.accepts(&json!("")));
        assert!(option.accepts(&json!("light")));
        assert!(!option.accepts(&json!("Light")));
        assert!(!option.accepts(&json!(false)));
        for (kind, choices, default) in [
            ("string", json!([]), json!("dark")),
            ("string", json!(["dark", "dark"]), json!("dark")),
            ("string", json!(["dark", "bad\u{001b}value"]), json!("dark")),
            ("string", json!(["light"]), json!("dark")),
            ("bool", json!(["light"]), json!(true)),
        ] {
            assert!(
                manifest_with_option(kind, choices, default)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        assert!(manifest_with_option("string", json!(null), json!("dark")).is_err());
        assert!(manifest_with_option("string", json!(["dark", 42]), json!("dark")).is_err());
    }

    #[test]
    fn validates_defaults_by_platform_and_keeps_general_defaults() {
        use serde_json::json;

        let metadata = json!({
            "schemaVersion": 1,
            "title": "Graphics",
            "description": "Graphics tools",
            "layers": {"home": ["linux", "darwin"]},
            "options": [{
                "layer": "home", "path": ["components", "graphics", "enabledPackages", "gimp3"],
                "type": "bool", "title": "GIMP", "description": "Image editor",
                "default": true, "defaultsByPlatform": {"darwin": false}
            }]
        });
        let manifest: Manifest = serde_json::from_value(metadata.clone()).unwrap();
        manifest.validate().unwrap();
        assert_eq!(
            manifest.options[0].default_for(Platform::Linux),
            Some(&json!(true))
        );
        assert_eq!(
            manifest.options[0].default_for(Platform::Darwin),
            Some(&json!(false))
        );

        let mut legacy = metadata.clone();
        legacy["options"][0]
            .as_object_mut()
            .unwrap()
            .remove("defaultsByPlatform");
        let manifest: Manifest = serde_json::from_value(legacy).unwrap();
        manifest.validate().unwrap();
        assert_eq!(
            manifest.options[0].default_for(Platform::Darwin),
            Some(&json!(true))
        );

        for invalid in [json!(null), json!({"macos": false})] {
            let mut invalid_manifest = metadata.clone();
            invalid_manifest["options"][0]["defaultsByPlatform"] = invalid;
            assert!(serde_json::from_value::<Manifest>(invalid_manifest).is_err());
        }
        let mut wrong_type = metadata.clone();
        wrong_type["options"][0]["defaultsByPlatform"]["darwin"] = json!("off");
        assert!(
            serde_json::from_value::<Manifest>(wrong_type)
                .unwrap()
                .validate()
                .is_err()
        );

        let mut wrong_scope = metadata.clone();
        wrong_scope["options"][0]["platforms"] = json!(["linux"]);
        assert!(
            serde_json::from_value::<Manifest>(wrong_scope)
                .unwrap()
                .validate()
                .is_err()
        );

        let mut wrong_choice = metadata;
        let option = &mut wrong_choice["options"][0];
        option["type"] = json!("string");
        option["default"] = json!("light");
        option["choices"] = json!(["light", "dark"]);
        option["defaultsByPlatform"]["darwin"] = json!("missing");
        assert!(
            serde_json::from_value::<Manifest>(wrong_choice)
                .unwrap()
                .validate()
                .is_err()
        );
    }

    #[test]
    fn cold_configure_does_not_fetch_a_remote_catalog() {
        let fixture = Fixture::new();
        let cache = fixture.0.join("cache");
        let source = SourceSpec {
            repository: "https://no-network.invalid/catalog.git".into(),
            reference: "1234567890123456789012345678901234567890".into(),
            mode: SourceMode::Pinned,
        };
        let error = discover_cached(&source, &cache).unwrap_err();
        assert!(error.contains("is not cached"));
        assert_eq!(fs::read_dir(&cache).unwrap().count(), 0);
    }
}
