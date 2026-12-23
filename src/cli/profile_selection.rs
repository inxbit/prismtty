use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use directories::BaseDirs;

use crate::config::{
    ConfigError, PrismConfig, RuleSpec, parse_profile_file_contents, read_profile_file_contents,
};
use crate::highlight::{
    HighlightError, Highlighter, RuleIdentityRegistry, over_rule_limits, strip_ansi,
};
use crate::profiles::{ProfileStore, is_generic_profile_set};
use crate::style::ColorMode;
use crate::terminal_text::{cut_untrusted, escape_untrusted, escape_untrusted_path};

use super::CliError;
use super::args::Options;

/// User profile directories are configuration inputs, not bulk data stores.
/// Bound both directory fan-out and aggregate bytes before parsing any file so
/// startup and dynamic detection cannot be made to retain an unbounded profile
/// graph from a hostile or accidentally populated profiles.d directory.
const MAX_PROFILES_D_FILES: usize = 128;
const MAX_PROFILES_D_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PROFILES_D_ENTRIES: usize = 1024;

pub(super) fn build_highlighter_for_profiles_with_store(
    options: &Options,
    store: &ProfileStore,
    profile_names: &[String],
    interactive: bool,
    overlay_config: &PrismConfig,
    rule_identities: &mut RuleIdentityRegistry,
) -> Result<Highlighter, CliError> {
    let config = build_config_for_profiles_with_store(store, profile_names, overlay_config)?;
    let enabled_profiles = config.enabled_profiles.clone();
    Highlighter::from_config_with_color_mode_and_identities(
        config,
        color_mode(options, interactive),
        rule_identities,
    )
    .map_err(|error| {
        profile_file_error(store, &enabled_profiles, &error)
            .or_else(|| overlay_file_error(options, overlay_config, &error))
            .unwrap_or_else(|| error.into())
    })
}

/// Names the profiles.d file of a rule that does not compile, when the rules
/// of `profiles` failed to compile together with `error`; otherwise returns
/// `error` as it is.
pub(super) fn name_profile_file(
    store: &ProfileStore,
    profiles: &[String],
    error: HighlightError,
) -> CliError {
    profile_file_error(store, profiles, &error).unwrap_or_else(|| error.into())
}

/// `error` with the first of `profiles` named that was read from a
/// profiles.d file whose rules fail alone with that same error. A rule is
/// compiled only once its profile is used, long after its file was read, so
/// this is asked only after a compile failed.
fn profile_file_error(
    store: &ProfileStore,
    profiles: &[String],
    error: &HighlightError,
) -> Option<CliError> {
    profiles.iter().find_map(|name| {
        let file = store.user_profile_file(name)?;
        same_error_in_file(file, store.profile(name)?.rules.clone(), error)
    })
}

/// `error` with the first configuration file named whose rules fail alone
/// with that same error, asked only after a compile failed. The files are
/// read again only when the rules this session took from them fail alone
/// too: on a profile switch, a file changed since the last reload is not
/// blamed.
fn overlay_file_error(
    options: &Options,
    overlay_config: &PrismConfig,
    error: &HighlightError,
) -> Option<CliError> {
    Highlighter::from_config(overlay_config.clone()).err()?;
    overlay_config_paths(options).iter().find_map(|path| {
        let config = PrismConfig::from_chromaterm_file(path).ok()?;
        same_error_in_file(path, config.rules, error)
    })
}

/// `error` with `path` named, when `rules`, read from that file, fail alone
/// with that same error, so the message is the one that refused the rules
/// together. The limit on all rules together names no file: its counts are
/// of every rule compiled together, and one file is not its cause.
fn same_error_in_file(
    path: &Path,
    rules: Vec<RuleSpec>,
    error: &HighlightError,
) -> Option<CliError> {
    if over_rule_limits(&rules) {
        return None;
    }
    let own_error = Highlighter::from_config(PrismConfig {
        rules,
        enabled_profiles: Vec::new(),
    })
    .err()?;
    (own_error.to_string() == error.to_string()).then(|| error_in_file(path, error))
}

/// An error in the content of the file at `path`, such as a bad style, with
/// the file named. A read or YAML error names the file already.
pub(super) fn config_error_in_file(path: &Path, error: ConfigError) -> CliError {
    match error {
        ConfigError::Read { .. } | ConfigError::YamlFile { .. } => error.into(),
        error => error_in_file(path, error),
    }
}

/// An error in the content of the file at `path` that is found after the
/// file is read, such as a rule that does not compile, with the file named.
pub(super) fn error_in_file(path: &Path, error: impl std::fmt::Display) -> CliError {
    CliError::Usage(format!("in {}: {error}", escape_untrusted_path(path)))
}

fn color_mode(options: &Options, interactive: bool) -> ColorMode {
    color_mode_for_context(options, interactive, terminal_supports_truecolor())
}

fn color_mode_for_context(
    options: &Options,
    _interactive: bool,
    terminal_truecolor: bool,
) -> ColorMode {
    if options.force_rgb || terminal_truecolor {
        ColorMode::TrueColor
    } else {
        ColorMode::Xterm256
    }
}

fn terminal_supports_truecolor() -> bool {
    std::env::var("COLORTERM")
        .map(|value| matches!(value.as_str(), "truecolor" | "24bit"))
        .unwrap_or(false)
}

#[cfg(test)]
thread_local! {
    /// Detection passes run on this thread. Each strips and scans the whole
    /// sample, so stream tests count them to see how often a read loop
    /// rescans.
    pub(super) static DETECTION_PASSES: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
    /// The length of the sample each of those passes was handed, in order.
    pub(super) static DETECTION_SAMPLE_LENGTHS: std::cell::RefCell<Vec<usize>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) fn select_profile_names_with_store(
    options: &Options,
    store: &ProfileStore,
    sample: &[u8],
) -> Result<Vec<String>, CliError> {
    select_profile_names(options, store, sample, true)
}

/// The profiles for `sample` as [`select_profile_names_with_store`] selects
/// them. Where `hints_count` is false, the weak `detection` hints of the
/// profiles select nothing: only a strong signal or a startup prompt does.
pub(super) fn select_profile_names(
    options: &Options,
    store: &ProfileStore,
    sample: &[u8],
    hints_count: bool,
) -> Result<Vec<String>, CliError> {
    Ok(if !options.profiles.is_empty() {
        options.profiles.clone()
    } else if options.no_auto_detect {
        vec!["generic".to_string()]
    } else {
        #[cfg(test)]
        DETECTION_PASSES.with(|passes| passes.set(passes.get() + 1));
        #[cfg(test)]
        DETECTION_SAMPLE_LENGTHS.with(|lengths| lengths.borrow_mut().push(sample.len()));
        let visible_sample = strip_ansi(sample);
        let sample_text = String::from_utf8_lossy(&visible_sample);
        if hints_count {
            store.detect_profiles(&sample_text)
        } else {
            store.detect_profiles_without_hints(&sample_text)
        }
    })
}

pub(super) fn build_config_for_profiles_with_store(
    store: &ProfileStore,
    profile_names: &[String],
    overlay_config: &PrismConfig,
) -> Result<PrismConfig, CliError> {
    let profile_refs: Vec<&str> = profile_names.iter().map(String::as_str).collect();
    Ok(PrismConfig::from_profiles(store, &profile_refs)?.merge(overlay_config.clone()))
}

pub(super) fn load_overlay_config(options: &Options) -> Result<PrismConfig, CliError> {
    let mut config = PrismConfig::default();
    for path in overlay_config_paths(options) {
        let file_config = PrismConfig::from_chromaterm_file(&path)
            .map_err(|error| config_error_in_file(&path, error))?;
        config = config.merge(file_config);
    }

    Ok(config)
}

/// The configuration files whose rules are merged over the profiles: the
/// `-c` file, or else each default file that exists.
fn overlay_config_paths(options: &Options) -> Vec<PathBuf> {
    match &options.config {
        Some(path) => vec![path.clone()],
        None => default_config_paths()
            .into_iter()
            .filter(|path| path.exists())
            .collect(),
    }
}

pub(super) fn auto_detect_enabled(options: &Options) -> bool {
    options.profiles.is_empty() && !options.no_auto_detect
}

pub(super) fn dynamic_profile_enabled(options: &Options, interactive: bool) -> bool {
    interactive && auto_detect_enabled(options) && !options.no_dynamic_profile
}

pub(super) fn should_continue_auto_detect(options: &Options, profile_names: &[String]) -> bool {
    auto_detect_enabled(options) && is_generic_profile_set(profile_names)
}

pub(super) struct ProfileReporter {
    show_profile: bool,
    auto_detect: bool,
    last_reported: Option<Vec<String>>,
}

impl ProfileReporter {
    pub(super) fn new(show_profile: bool, auto_detect: bool) -> Self {
        Self {
            show_profile,
            auto_detect,
            last_reported: None,
        }
    }

    pub(super) fn report(&mut self, profile_names: &[String]) {
        if let Some(message) = self.message_for(profile_names) {
            super::diagnostic(format_args!("{message}"));
        }
    }

    fn message_for(&mut self, profile_names: &[String]) -> Option<String> {
        if !self.show_profile {
            return None;
        }
        if self.auto_detect && is_generic_profile_set(profile_names) && self.last_reported.is_none()
        {
            return None;
        }
        if self
            .last_reported
            .as_ref()
            .is_some_and(|reported| reported == profile_names)
        {
            return None;
        }
        self.last_reported = Some(profile_names.to_vec());
        let display_names = profile_names
            .iter()
            .map(|name| escape_untrusted(&cut_untrusted(name)))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!("prismtty: profiles selected: {}", display_names))
    }
}

pub(super) fn profile_store() -> Result<ProfileStore, CliError> {
    let mut store = ProfileStore::builtin();
    for (path, loaded) in load_profiles_d()? {
        let name = loaded.meta.name.clone();
        let earlier_file = store.user_profile_file(&name).map(escape_untrusted_path);
        let shadowed = store
            .try_insert_user_profile(
                loaded.meta.name,
                loaded.meta.inherits,
                loaded.meta.detection,
                loaded.rules,
            )
            .map_err(|error| error_in_file(&path, error))?;
        store.set_user_profile_file(&name, &path);
        if shadowed {
            let name = escape_untrusted(&cut_untrusted(&name));
            let file = escape_untrusted_path(&path);
            match earlier_file {
                Some(earlier_file) => super::diagnostic(format_args!(
                    "prismtty: user profile '{name}' from {file} overrides the profile of the same name from {earlier_file}"
                )),
                None => super::diagnostic(format_args!(
                    "prismtty: user profile '{name}' from {file} overrides the built-in profile of the same name"
                )),
            }
        }
    }
    Ok(store)
}

fn default_config_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = config_home_dir() {
        paths.push(home.join(".chromaterm.yml"));
        paths.push(home.join(".chromaterm.yaml"));
    }
    if let Some(config_dir) = config_base_dir() {
        paths.push(config_dir.join("chromaterm").join("chromaterm.yml"));
        paths.push(config_dir.join("chromaterm").join("chromaterm.yaml"));
        paths.push(config_dir.join("prismtty").join("config.yml"));
        paths.push(config_dir.join("prismtty").join("config.yaml"));
    }
    paths.push(PathBuf::from("/etc/chromaterm/chromaterm.yml"));
    paths.push(PathBuf::from("/etc/chromaterm/chromaterm.yaml"));
    paths
}

/// The profiles in profiles.d, each with the file it was read from.
fn load_profiles_d() -> Result<Vec<(PathBuf, crate::config::LoadedProfileFile)>, CliError> {
    let Some(config_dir) = config_base_dir() else {
        return Ok(Vec::new());
    };
    load_profiles_d_from_config_dir(&config_dir)
}

fn load_profiles_d_from_config_dir(
    config_dir: &Path,
) -> Result<Vec<(PathBuf, crate::config::LoadedProfileFile)>, CliError> {
    let mut profiles = Vec::new();
    let dir = config_dir.join("prismtty").join("profiles.d");
    if !dir.exists() {
        return Ok(profiles);
    }

    let unreadable = |error: io::Error| {
        io::Error::new(
            error.kind(),
            format!(
                "cannot read profiles.d directory {}: {error}",
                escape_untrusted_path(&dir)
            ),
        )
    };
    let mut entries = Vec::new();
    let mut directory_entry_count = 0_usize;
    for entry in fs::read_dir(&dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        directory_entry_count = directory_entry_count.saturating_add(1);
        enforce_profiles_d_entry_budget(directory_entry_count)?;
        let path = entry.path();
        // `fs::metadata` follows symlinks (unlike `DirEntry::file_type`) so
        // symlinked profiles install by dotfile managers are discovered; a
        // broken symlink is skipped like any other non-file entry.
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_file() && is_yaml(&path) {
            enforce_profiles_d_budget(entries.len() + 1, 0)?;
            entries.push(path);
        }
    }
    entries.sort();

    // Read each path exactly once, retain that bounded snapshot, and enforce
    // the aggregate against bytes actually read before parsing any YAML. This
    // prevents a symlink target or regular file from growing/swapping between
    // a metadata pass and a later reopen.
    let mut sources = Vec::with_capacity(entries.len());
    let mut aggregate_bytes = 0_u64;
    for path in entries {
        let input = read_profile_file_contents(&path)?;
        aggregate_bytes = aggregate_bytes.saturating_add(input.len() as u64);
        enforce_profiles_d_budget(sources.len() + 1, aggregate_bytes)?;
        sources.push((path, input));
    }

    for (path, input) in sources {
        let loaded = parse_profile_file_contents(&path, &input)
            .map_err(|error| config_error_in_file(&path, error))?;
        profiles.push((path, loaded));
    }

    Ok(profiles)
}

fn enforce_profiles_d_budget(file_count: usize, aggregate_bytes: u64) -> Result<(), CliError> {
    if file_count > MAX_PROFILES_D_FILES {
        return Err(CliError::Usage(format!(
            "profiles.d contains {file_count} profile files; limit is {MAX_PROFILES_D_FILES}"
        )));
    }
    if aggregate_bytes > MAX_PROFILES_D_BYTES {
        return Err(CliError::Usage(format!(
            "profiles.d aggregate size is {aggregate_bytes} bytes; limit is {MAX_PROFILES_D_BYTES} bytes"
        )));
    }
    Ok(())
}

fn enforce_profiles_d_entry_budget(entry_count: usize) -> Result<(), CliError> {
    if entry_count > MAX_PROFILES_D_ENTRIES {
        return Err(CliError::Usage(format!(
            "profiles.d contains more than {MAX_PROFILES_D_ENTRIES} directory entries"
        )));
    }
    Ok(())
}

fn config_base_dir() -> Option<PathBuf> {
    // The XDG Base Directory spec treats a relative value (or an empty one)
    // as invalid: honouring it would load config from the current directory.
    if let Some(path) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        if path.is_absolute() {
            return Some(path);
        }
    }
    config_home_dir().map(|home| home.join(".config"))
}

/// The home directory that configuration is looked up under. A relative
/// `HOME` is not taken for one, for the reason a relative `XDG_CONFIG_HOME`
/// is not: it names a directory under wherever PrismTTY happens to run.
fn config_home_dir() -> Option<PathBuf> {
    BaseDirs::new()
        .map(|base_dirs| base_dirs.home_dir().to_path_buf())
        .filter(|home| home.is_absolute())
}

fn is_yaml(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("yml" | "yaml")
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    #[test]
    fn profiles_d_budget_accepts_exact_limits() {
        assert!(
            super::enforce_profiles_d_budget(
                super::MAX_PROFILES_D_FILES,
                super::MAX_PROFILES_D_BYTES,
            )
            .is_ok()
        );
    }

    #[test]
    fn profiles_d_budget_rejects_excess_files_or_bytes() {
        let too_many = super::enforce_profiles_d_budget(
            super::MAX_PROFILES_D_FILES + 1,
            super::MAX_PROFILES_D_BYTES,
        )
        .expect_err("one extra profile file must be rejected")
        .to_string();
        assert!(too_many.contains("profile files"), "{too_many}");

        let too_large = super::enforce_profiles_d_budget(
            super::MAX_PROFILES_D_FILES,
            super::MAX_PROFILES_D_BYTES + 1,
        )
        .expect_err("one extra aggregate byte must be rejected")
        .to_string();
        assert!(too_large.contains("aggregate size"), "{too_large}");
    }

    #[test]
    fn profiles_d_directory_entry_budget_has_an_exact_boundary() {
        assert!(super::enforce_profiles_d_entry_budget(super::MAX_PROFILES_D_ENTRIES).is_ok());
        let error = super::enforce_profiles_d_entry_budget(super::MAX_PROFILES_D_ENTRIES + 1)
            .expect_err("one extra directory entry must be rejected")
            .to_string();
        assert!(error.contains("directory entries"), "{error}");
    }

    #[test]
    fn load_profiles_d_rejects_excess_files_before_parsing() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let profiles_dir = temp.path().join("prismtty").join("profiles.d");
        fs::create_dir_all(&profiles_dir).expect("profiles.d creates");
        for index in 0..=super::MAX_PROFILES_D_FILES {
            fs::write(profiles_dir.join(format!("{index:03}.yaml")), b"")
                .expect("empty profile placeholder writes");
        }

        let error = super::load_profiles_d_from_config_dir(temp.path())
            .expect_err("directory fan-out must be rejected before YAML parsing")
            .to_string();
        assert!(error.contains("profile files"), "{error}");
    }

    #[test]
    fn load_profiles_d_stops_enumerating_excess_non_profile_entries() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let profiles_dir = temp.path().join("prismtty").join("profiles.d");
        fs::create_dir_all(&profiles_dir).expect("profiles.d creates");
        for index in 0..=super::MAX_PROFILES_D_ENTRIES {
            fs::write(profiles_dir.join(format!("backup-{index:04}.txt")), b"")
                .expect("non-profile placeholder writes");
        }

        let error = super::load_profiles_d_from_config_dir(temp.path())
            .expect_err("directory traversal fan-out must be bounded")
            .to_string();
        assert!(error.contains("directory entries"), "{error}");
    }

    #[test]
    fn interactive_color_mode_keeps_truecolor_when_terminal_supports_it() {
        let options = super::Options::default();
        assert_eq!(
            super::color_mode_for_context(&options, true, true),
            super::ColorMode::TrueColor
        );
        assert_eq!(
            super::color_mode_for_context(&options, true, false),
            super::ColorMode::Xterm256
        );

        let options = super::Options {
            force_rgb: true,
            ..super::Options::default()
        };
        assert_eq!(
            super::color_mode_for_context(&options, true, true),
            super::ColorMode::TrueColor
        );
    }

    #[test]
    fn profile_reporter_waits_for_auto_detect_promotion() {
        let mut reporter = super::ProfileReporter::new(true, true);

        assert!(reporter.message_for(&["generic".to_string()]).is_none());
        assert_eq!(
            reporter.message_for(&["generic".to_string(), "cisco".to_string()]),
            Some("prismtty: profiles selected: generic, cisco".to_string())
        );
    }

    #[test]
    fn profile_reporter_escapes_untrusted_profile_names() {
        let mut reporter = super::ProfileReporter::new(true, false);
        let message = reporter
            .message_for(&["router\u{1b}]0;title\u{7}".to_string()])
            .expect("forced profile is reported");

        assert_eq!(
            message,
            "prismtty: profiles selected: router\\x1b]0;title\\x07"
        );
    }

    #[test]
    fn dynamic_profile_switching_is_default_only_for_interactive_auto_detect() {
        let options = super::Options::default();
        assert!(super::dynamic_profile_enabled(&options, true));
        assert!(!super::dynamic_profile_enabled(&options, false));

        let forced = super::Options {
            profiles: vec!["juniper".to_string()],
            ..super::Options::default()
        };
        assert!(!super::dynamic_profile_enabled(&forced, true));

        let no_auto = super::Options {
            no_auto_detect: true,
            ..super::Options::default()
        };
        assert!(!super::dynamic_profile_enabled(&no_auto, true));

        let opt_out = super::Options {
            no_dynamic_profile: true,
            ..super::Options::default()
        };
        assert!(!super::dynamic_profile_enabled(&opt_out, true));
    }

    #[test]
    fn load_profiles_d_skips_yaml_named_directories() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let profiles_dir = temp.path().join("prismtty").join("profiles.d");
        fs::create_dir_all(profiles_dir.join("backup.yaml")).expect("yaml directory creates");
        fs::write(
            profiles_dir.join("router.yml"),
            r##"
profile:
  name: router
rules:
  - description: router prompt
    regex: '^router#'
    color: f#ffffff
"##,
        )
        .expect("profile writes");

        let profiles =
            super::load_profiles_d_from_config_dir(temp.path()).expect("profiles.d loads");

        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].1.meta.name, "router");
    }

    // Dotfile managers (stow, chezmoi) install profiles.d entries as symlinks.
    // Discovery must follow them; `DirEntry::file_type()` does not, which used
    // to silently skip every symlinked profile.
    #[test]
    fn load_profiles_d_follows_symlinked_profile_files() {
        let temp = tempfile::tempdir().expect("tempdir creates");
        let profiles_dir = temp.path().join("prismtty").join("profiles.d");
        fs::create_dir_all(&profiles_dir).expect("profiles.d creates");
        let target = temp.path().join("router-target.yml");
        fs::write(
            &target,
            r##"
profile:
  name: router
rules:
  - description: router prompt
    regex: '^router#'
    color: f#ffffff
"##,
        )
        .expect("profile target writes");
        std::os::unix::fs::symlink(&target, profiles_dir.join("router.yml"))
            .expect("symlink creates");

        let profiles =
            super::load_profiles_d_from_config_dir(temp.path()).expect("profiles.d loads");

        assert_eq!(
            profiles.len(),
            1,
            "symlinked profile file must be discovered"
        );
        assert_eq!(profiles[0].1.meta.name, "router");
    }
}
