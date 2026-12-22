//! Deterministic optimistic-write cases; no sleeps or timing assertions.
mod support;
use crikey_config::command_preferences::{CommandPreference, CommandPreferences, KEY_COMMAND_PREFERENCES};
use crikey_config::{ConfigError, ConfigLayer, ConfigStore};
use crikey_core::{command::CommandRef, PluginId};
use support::Fixture;

fn preferences() -> CommandPreferences {
    CommandPreferences {
        records: vec![CommandPreference {
            reference: CommandRef {
                provider_id: PluginId("unavailable.owner".into()),
                command_id: "retained".into(),
            },
            hidden: true,
            alias: Some("saved".into()),
            hotkey: None,
        }],
        ..Default::default()
    }
}

#[test]
fn stale_writer_cannot_overwrite_unrelated_external_key() {
    let fixture = Fixture::new("transaction-external");
    fixture.user_global("[launcher]\nmax-results = 10\n");
    let mut stale = fixture.load().unwrap();
    let expected = stale.revision();
    fixture.user_global("[launcher]\nmax-results = 20\nexternal-key = \"keep\"\n");
    assert!(matches!(
        stale.commit_command_preferences_if_revision(&preferences(), false, &expected),
        Err(ConfigError::Conflict)
    ));
    assert_eq!(stale.get("launcher.max-results"), Some("10"));
    let fresh = fixture.load().unwrap();
    assert_eq!(fresh.get("launcher.external-key"), Some("keep"));
    assert_eq!(fresh.get(KEY_COMMAND_PREFERENCES), None);
}

#[test]
fn two_admitted_writers_have_exactly_one_winner() {
    let fixture = Fixture::new("transaction-writers");
    let first = fixture.load().unwrap();
    let second = fixture.load().unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = [first, second]
        .into_iter()
        .enumerate()
        .map(|(index, mut store)| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                let expected = store.revision();
                barrier.wait();
                store.commit_user_global("launcher.writer", &index.to_string(), &expected)
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(ConfigError::Conflict)))
            .count(),
        1
    );
}

#[test]
fn creation_deletion_and_atomic_replacement_conflict() {
    let fixture = Fixture::new("transaction-identities");
    let mut before_create = fixture.load().unwrap();
    fixture.user_global("[launcher]\nvalue = 1\n");
    assert!(matches!(
        before_create.commit_user_global("launcher.edit", "one", &before_create.revision()),
        Err(ConfigError::Conflict)
    ));
    let mut before_delete = fixture.load().unwrap();
    fixture.remove_user_global();
    assert!(matches!(
        before_delete.commit_user_global("launcher.edit", "two", &before_delete.revision()),
        Err(ConfigError::Conflict)
    ));
    fixture.user_global("[launcher]\nvalue = 1\n");
    let mut before_replace = fixture.load().unwrap();
    // NamedTempFile uses portable replace-existing semantics on Windows too.
    let mut replacement = tempfile::NamedTempFile::new_in(fixture.config_dir()).unwrap();
    std::io::Write::write_all(&mut replacement, b"[launcher]\nvalue = 2\n").unwrap();
    replacement.persist(before_replace.config_path()).unwrap();
    assert!(matches!(
        before_replace.commit_user_global("launcher.edit", "three", &before_replace.revision()),
        Err(ConfigError::Conflict)
    ));
}

#[test]
fn failed_lock_acquisition_preserves_published_state_and_disk() {
    let fixture = Fixture::new("transaction-failure");
    fixture.user_global("[launcher]\nvalue = \"original\"\n");
    let mut store = fixture.load().unwrap();
    let revision = store.revision();
    let original = std::fs::read(store.config_path()).unwrap();
    std::fs::create_dir(fixture.config_dir().join(".configuration-writer.lock")).unwrap();
    assert!(matches!(
        store.commit_user_global("launcher.value", "replacement", &revision),
        Err(ConfigError::Write { .. })
    ));
    assert_eq!(store.get("launcher.value"), Some("original"));
    assert_eq!(store.revision(), revision);
    assert_eq!(std::fs::read(store.config_path()).unwrap(), original);
}

#[test]
fn profile_session_and_shadowed_document_changes_are_retained() {
    let fixture = Fixture::new("transaction-shadowing");
    fixture.user_global("[launcher]\nprofile = \"work\"\n");
    fixture.profile("work", "[launcher]\nvalue = \"profile\"\n");
    fixture.policy("[launcher]\npolicy-only = \"keep\"\n");
    let overrides = vec![("launcher.value".into(), "session".into())];
    let mut store =
        ConfigStore::load_with_overrides(&fixture.directories(), Some(&fixture.policy_path()), &overrides)
            .unwrap();
    store
        .commit_user_global("launcher.value", "user", &store.revision())
        .unwrap();
    assert_eq!(store.get("launcher.value"), Some("session"));
    assert_eq!(
        store.layer_of("launcher.value"),
        Some(ConfigLayer::SessionOverride)
    );
    assert_eq!(store.get("launcher.policy-only"), Some("keep"));
    fixture.profile("work", "[launcher]\nvalue = \"changed-but-shadowed\"\n");
    assert!(matches!(
        store.commit_command_preferences_if_revision(&preferences(), false, &store.revision()),
        Err(ConfigError::Conflict)
    ));
}

#[test]
fn session_preferences_never_touch_disk_and_unavailable_refs_remain_editable() {
    let fixture = Fixture::new("transaction-session");
    let mut store = fixture.load().unwrap();
    let document = preferences();
    store
        .commit_command_preferences_if_revision(&document, true, &store.revision())
        .unwrap();
    assert!(!store.config_path().exists());
    assert!(!fixture.config_dir().join(".configuration-writer.lock").exists());
    assert_eq!(
        store
            .command_preferences_at(ConfigLayer::SessionOverride)
            .unwrap(),
        Some(document)
    );
}

#[test]
fn revisions_and_preference_parse_errors_never_expose_source_values() {
    let fixture = Fixture::new("transaction-redaction");
    fixture.user_global("[plugins.modern.example.settings]\nsecret = \"private-token\"\n");
    let store = fixture.load().unwrap();
    assert!(!format!("{:?}", store.revision()).contains("private-token"));
    let error = CommandPreferences::decode("private-token = [invalid").unwrap_err();
    assert!(!error.contains("private-token"));
}

#[test]
fn subprocess_transaction_writer() {
    let Some(root) = std::env::var_os("CRIKEY_TRANSACTION_CHILD_ROOT") else {
        return;
    };
    let environment = [
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "CRIKEY_CONFIG_DIR",
        "CRIKEY_DATA_DIR",
        "CRIKEY_CACHE_DIR",
        "CRIKEY_STATE_DIR",
    ]
    .into_iter()
    .fold(
        crikey_platform::DirectoryEnvironment::new(),
        |environment, key| environment.set(key, &root),
    );
    let directories = crikey_platform::StandardDirectories::resolve(
        crikey_platform::DirectoryConvention::current(),
        &environment,
    )
    .unwrap();
    let mut store = ConfigStore::load_with_policy(&directories, None).unwrap();
    let expected = store.revision();
    println!("\nTRANSACTION_CHILD_READY");
    std::io::Write::flush(&mut std::io::stdout()).unwrap();
    let mut command = String::new();
    std::io::stdin().read_line(&mut command).unwrap();
    assert_eq!(command.trim(), "commit");
    assert!(matches!(
        store.commit_user_global("launcher.child", "stale", &expected),
        Err(ConfigError::Conflict)
    ));
}

#[test]
fn a_separate_process_cannot_overwrite_the_committed_revision() {
    use std::io::{BufRead, Write};
    let fixture = Fixture::new("transaction-process");
    let mut store = fixture.load_without_policy().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "subprocess_transaction_writer", "--nocapture"])
        .env("CRIKEY_TRANSACTION_CHILD_ROOT", fixture.config_dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        assert_ne!(
            output.read_line(&mut line).unwrap(),
            0,
            "child exited before loading its snapshot"
        );
        if line.contains("TRANSACTION_CHILD_READY") {
            break;
        }
    }
    store
        .commit_user_global("launcher.parent", "committed", &store.revision())
        .unwrap();
    child.stdin.take().unwrap().write_all(b"commit\n").unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(
        fixture.load_without_policy().unwrap().get("launcher.parent"),
        Some("committed")
    );
    assert_eq!(fixture.load_without_policy().unwrap().get("launcher.child"), None);
}

#[test]
fn explicit_stale_revision_is_rejected_even_after_local_publication() {
    let fixture = Fixture::new("transaction-local-revision");
    let mut store = fixture.load().unwrap();
    let old_revision = store.revision();
    store
        .commit_command_preferences_if_revision(&preferences(), false, &old_revision)
        .unwrap();
    assert_eq!(
        store.command_preferences_at(ConfigLayer::UserGlobal).unwrap(),
        Some(preferences())
    );
    assert!(matches!(
        store.commit_user_global("launcher.value", "stale", &old_revision),
        Err(ConfigError::Conflict)
    ));
    assert_eq!(store.get("launcher.value"), None);
}

#[test]
fn selecting_a_new_profile_publishes_its_actual_effective_values() {
    let fixture = Fixture::new("transaction-profile-selection");
    fixture.profile("work", "[launcher]\nvalue = \"work\"\n");
    fixture.profile("home", "[launcher]\nvalue = \"home\"\n");
    fixture.user_global("[launcher]\nprofile = \"work\"\n");
    let mut store = fixture.load().unwrap();
    store
        .commit_user_global("launcher.profile", "home", &store.revision())
        .unwrap();
    assert_eq!(store.get("launcher.value"), Some("home"));
    assert_eq!(store.layer_of("launcher.value"), Some(ConfigLayer::Profile));
}

#[test]
fn invalid_new_profile_is_rejected_before_persisting_or_publishing() {
    let fixture = Fixture::new("transaction-profile-invalid");
    fixture.profile("broken", "[launcher]\nvalue = [invalid\n");
    let mut store = fixture.load().unwrap();
    let revision = store.revision();
    assert!(matches!(
        store.commit_user_global("launcher.profile", "broken", &revision),
        Err(ConfigError::Parse { .. })
    ));
    assert_eq!(store.revision(), revision);
    assert!(!store.config_path().exists());
    assert_eq!(store.get("launcher.profile"), None);
}

#[test]
fn session_preferences_reject_external_changes_to_a_shadowed_profile() {
    let fixture = Fixture::new("transaction-session-shadowed-source");
    fixture.user_global("[launcher]\nprofile = \"work\"\n");
    fixture.profile("work", "[launcher]\nvalue = \"profile\"\n");
    let overrides = vec![("launcher.value".to_owned(), "session".to_owned())];
    let mut store =
        ConfigStore::load_with_overrides(&fixture.directories(), Some(&fixture.policy_path()), &overrides)
            .unwrap();
    let original = preferences();
    store
        .commit_command_preferences_if_revision(&original, true, &store.revision())
        .unwrap();
    let expected = store.revision();
    fixture.profile("work", "[launcher]\nvalue = \"external-but-shadowed\"\n");
    let disk_before = std::fs::read(store.config_path()).unwrap();
    assert!(matches!(
        store.commit_command_preferences_if_revision(&CommandPreferences::default(), true, &expected),
        Err(ConfigError::Conflict)
    ));
    assert_eq!(store.revision(), expected);
    assert_eq!(store.get("launcher.value"), Some("session"));
    assert_eq!(
        store
            .command_preferences_at(ConfigLayer::SessionOverride)
            .unwrap(),
        Some(original)
    );
    assert_eq!(std::fs::read(store.config_path()).unwrap(), disk_before);
    assert!(!fixture.config_dir().join(".configuration-writer.lock").exists());
}

#[test]
fn directories_are_rejected_at_every_configuration_document_path() {
    for kind in ["global", "profile", "policy", "plugin"] {
        let fixture = Fixture::new(&format!("transaction-directory-document-{kind}"));
        let path = match kind {
            "global" => fixture.config_dir().join("config.toml"),
            "profile" => {
                fixture.user_global("[launcher]\nprofile = \"work\"\n");
                fixture.config_dir().join("profiles").join("work.toml")
            }
            "policy" => fixture.policy_path(),
            "plugin" => fixture.config_dir().join("plugins").join("modern.example.toml"),
            _ => unreachable!(),
        };
        std::fs::create_dir_all(&path).unwrap();
        assert!(
            matches!(fixture.load(), Err(ConfigError::Read { path: actual, .. }) if actual == path),
            "{kind} directory must not be treated as an absent optional document"
        );
    }
}

#[test]
fn empty_plugin_directory_remains_a_valid_watched_directory() {
    let fixture = Fixture::new("transaction-empty-plugin-directory");
    std::fs::create_dir(fixture.config_dir().join("plugins")).unwrap();
    let mut store = fixture.load().unwrap();
    let expected = store.revision();
    fixture.plugin_settings("modern.example", "[settings]\nvalue = \"created\"\n");
    assert!(matches!(
        store.commit_command_preferences_if_revision(&preferences(), true, &expected),
        Err(ConfigError::Conflict)
    ));
}

fn plugin_owner(fixture: &Fixture) -> crikey_config::DiscoveredSchema {
    crikey_config::DiscoveredSchema {
        plugin: PluginId("modern.example".into()),
        package: fixture.config_dir().join("installed-example"),
        section: support::schema(
            "[[configuration.field]]\nname = \"limit\"\ntype = \"integer\"\n\
             default = 10\nminimum = 1\nmaximum = 100\n",
        ),
    }
}

#[test]
fn plugin_transaction_writes_the_consumer_file_and_preserves_raw_unrelated_fields() {
    let fixture = Fixture::new("plugin-transaction-consumer");
    fixture.user_global("[plugins.modern.example.settings]\nlimit = 2\n");
    fixture.plugin_settings(
        "modern.example",
        "enabled = false\n[settings]\nlimit = 3\nunknown = \"keep\"\n",
    );
    fixture.plugin_settings("modern.other", "[settings]\nvalue = \"other\"\n");
    let global = std::fs::read(fixture.config_dir().join("config.toml")).unwrap();
    let other = std::fs::read(fixture.config_dir().join("plugins/modern.other.toml")).unwrap();
    let owner = plugin_owner(&fixture);
    let mut store = fixture.load().unwrap();
    store.register_discovered_schema(&owner);
    store
        .commit_plugin_user(&owner, "limit", "42", &store.revision())
        .unwrap();
    let mut consumer = fixture.load().unwrap();
    consumer.register_discovered_schema(&owner);
    let key = "plugins.modern.example.settings.limit";
    assert_eq!(consumer.get(key), Some("42"));
    assert_eq!(consumer.layer_of(key), Some(ConfigLayer::UserPlugin));
    assert_eq!(store.get(key), consumer.get(key));
    assert_eq!(consumer.get("plugins.modern.example.enabled"), Some("false"));
    assert_eq!(
        consumer.get("plugins.modern.example.settings.unknown"),
        Some("keep")
    );
    assert_eq!(
        std::fs::read(fixture.config_dir().join("config.toml")).unwrap(),
        global
    );
    assert_eq!(
        std::fs::read(fixture.config_dir().join("plugins/modern.other.toml")).unwrap(),
        other
    );
}

#[test]
fn plugin_transaction_retains_policy_profile_schema_and_session_shadowing() {
    let fixture = Fixture::new("plugin-transaction-shadowing");
    fixture.user_global("[launcher]\nprofile = \"work\"\n");
    fixture.profile("work", "[launcher]\nvalue = \"profile\"\n");
    fixture.policy("[launcher]\npolicy-only = \"policy\"\n");
    let key = "plugins.modern.example.settings.limit";
    let overrides = vec![(key.to_owned(), "99".to_owned())];
    let mut store =
        ConfigStore::load_with_overrides(&fixture.directories(), Some(&fixture.policy_path()), &overrides)
            .unwrap();
    let owner = plugin_owner(&fixture);
    assert!(store.register_discovered_schema(&owner).is_empty());
    store
        .commit_plugin_user(&owner, "limit", "42", &store.revision())
        .unwrap();
    assert_eq!(store.get(key), Some("99"));
    assert_eq!(store.layer_of(key), Some(ConfigLayer::SessionOverride));
    assert_eq!(store.get("launcher.value"), Some("profile"));
    assert_eq!(store.get("launcher.policy-only"), Some("policy"));
    let restarted = store.reload_without_session_overrides().unwrap();
    assert_eq!(restarted.get(key), Some("42"));
    assert_eq!(restarted.layer_of(key), Some(ConfigLayer::UserPlugin));
    fixture.profile("work", "[launcher]\nvalue = \"external\"\n");
    assert!(matches!(
        store.commit_plugin_user(&owner, "limit", "43", &store.revision()),
        Err(ConfigError::Conflict)
    ));
}

#[test]
fn plugin_writers_share_global_writer_authority() {
    let fixture = Fixture::new("plugin-transaction-writers");
    let owner = plugin_owner(&fixture);
    let mut first = fixture.load().unwrap();
    let mut second = fixture.load().unwrap();
    first.register_discovered_schema(&owner);
    second.register_discovered_schema(&owner);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles: Vec<_> = [first, second]
        .into_iter()
        .enumerate()
        .map(|(index, mut store)| {
            let barrier = barrier.clone();
            let owner = owner.clone();
            std::thread::spawn(move || {
                let expected = store.revision();
                barrier.wait();
                if index == 0 {
                    store.commit_plugin_user(&owner, "limit", "42", &expected)
                } else {
                    store.commit_user_global("launcher.writer", "other", &expected)
                }
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Err(ConfigError::Conflict)))
            .count(),
        1
    );
}

#[test]
fn plugin_owner_schema_and_validation_are_admission_authority() {
    let fixture = Fixture::new("plugin-transaction-schema");
    let mut owner = plugin_owner(&fixture);
    owner.section.fields[0].secret = true;
    let mut store = fixture.load().unwrap();
    store.register_plugin_schema(&owner.plugin, &owner.section);
    assert!(matches!(
        store.commit_plugin_user(&owner, "limit", "42", &store.revision()),
        Err(ConfigError::Setting { .. })
    ));
    store.register_discovered_schema(&owner);
    let expected = store.revision();
    for (field, value) in [("missing", "42"), ("limit", "0"), ("limit", "private-token")] {
        let error = store
            .commit_plugin_user(&owner, field, value, &expected)
            .unwrap_err();
        assert!(!format!("{error:?}").contains("private-token"));
        assert!(!error.to_string().contains("private-token"));
    }
    let mut replacement = owner.clone();
    replacement.section =
        support::schema("[[configuration.field]]\nname = \"limit\"\ntype = \"integer\"\ndefault = 20\n");
    store.register_discovered_schema(&replacement);
    assert_ne!(store.revision(), expected);
    assert!(matches!(
        store.commit_plugin_user(&replacement, "limit", "42", &expected),
        Err(ConfigError::Conflict)
    ));
    assert!(matches!(
        store.commit_plugin_user(&owner, "limit", "42", &store.revision()),
        Err(ConfigError::Conflict)
    ));
    let mut moved = replacement.clone();
    moved.package = fixture.config_dir().join("another-package");
    assert!(matches!(
        store.commit_plugin_user(&moved, "limit", "42", &store.revision()),
        Err(ConfigError::Conflict)
    ));
    assert!(!fixture.config_dir().join("plugins").exists());
}

#[test]
fn plugin_transaction_rejects_portably_unsafe_ids_without_creating_paths() {
    let fixture = Fixture::new("plugin-transaction-paths");
    for id in [
        "../outside",
        "modern.a/b",
        "modern.a\\b",
        "modern.a:b",
        "modern.a.",
        "bare",
        "CON.example",
        "lPt1.example",
    ] {
        let mut owner = plugin_owner(&fixture);
        owner.plugin = PluginId(id.into());
        let mut store = fixture.load().unwrap();
        store.register_discovered_schema(&owner);
        assert!(matches!(
            store.commit_plugin_user(&owner, "limit", "42", &store.revision()),
            Err(ConfigError::Setting { .. })
        ));
    }
    assert!(!fixture.config_dir().join("plugins").exists());
}

#[test]
fn plugin_target_creation_deletion_and_replacement_are_conflicts() {
    let fixture = Fixture::new("plugin-transaction-external");
    let owner = plugin_owner(&fixture);
    for operation in ["create", "delete", "replace"] {
        if operation == "create" {
            fixture.remove_plugin_settings("modern.example");
        } else {
            fixture.plugin_settings("modern.example", "[settings]\nlimit = 1\n");
        }
        let mut store = fixture.load().unwrap();
        store.register_discovered_schema(&owner);
        let expected = store.revision();
        match operation {
            "create" => fixture.plugin_settings("modern.example", "[settings]\nlimit = 2\n"),
            "delete" => fixture.remove_plugin_settings("modern.example"),
            "replace" => {
                let mut replacement = tempfile::NamedTempFile::new_in(fixture.config_dir()).unwrap();
                std::io::Write::write_all(&mut replacement, b"[settings]\nlimit = 2\n").unwrap();
                replacement
                    .persist(fixture.config_dir().join("plugins/modern.example.toml"))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert!(matches!(
            store.commit_plugin_user(&owner, "limit", "42", &expected),
            Err(ConfigError::Conflict)
        ));
        assert_eq!(store.revision(), expected);
    }
}

#[cfg(unix)]
#[test]
fn plugin_transaction_refuses_symlinks_and_keeps_files_private() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let fixture = Fixture::new("plugin-transaction-symlinks");
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(
        outside.path().join("modern.example.toml"),
        "[settings]\nlimit = 1\n",
    )
    .unwrap();
    symlink(outside.path(), fixture.config_dir().join("plugins")).unwrap();
    let owner = plugin_owner(&fixture);
    let mut store = fixture.load().unwrap();
    store.register_discovered_schema(&owner);
    assert!(matches!(
        store.commit_plugin_user(&owner, "limit", "42", &store.revision()),
        Err(ConfigError::Write { .. })
    ));
    std::fs::remove_file(fixture.config_dir().join("plugins")).unwrap();
    std::fs::create_dir(fixture.config_dir().join("plugins")).unwrap();
    symlink(
        outside.path().join("modern.example.toml"),
        fixture.config_dir().join("plugins/modern.example.toml"),
    )
    .unwrap();
    let mut store = fixture.load().unwrap();
    store.register_discovered_schema(&owner);
    assert!(matches!(
        store.commit_plugin_user(&owner, "limit", "42", &store.revision()),
        Err(ConfigError::Write { .. })
    ));
    assert_eq!(
        std::fs::read_to_string(outside.path().join("modern.example.toml")).unwrap(),
        "[settings]\nlimit = 1\n"
    );
    std::fs::remove_file(fixture.config_dir().join("plugins/modern.example.toml")).unwrap();
    let mut store = fixture.load().unwrap();
    store.register_discovered_schema(&owner);
    store
        .commit_plugin_user(&owner, "limit", "42", &store.revision())
        .unwrap();
    let path = fixture.config_dir().join("plugins/modern.example.toml");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let mut store = store.reload().unwrap();
    store
        .commit_plugin_user(&owner, "limit", "43", &store.revision())
        .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn plugin_transaction_rejects_a_declared_but_inapplicable_field() {
    let fixture = Fixture::new("plugin-transaction-platform");
    let mut owner = plugin_owner(&fixture);
    let elsewhere = if std::env::consts::OS == "windows" {
        "linux"
    } else {
        "windows"
    };
    owner.section = support::schema(&format!(
        "[[configuration.field]]\nname = \"limit\"\nplatforms = [\"{elsewhere}\"]\n",
    ));
    let mut store = fixture.load().unwrap();
    assert!(store.register_discovered_schema(&owner).is_empty());
    let expected = store.revision();
    assert!(matches!(
        store.commit_plugin_user(&owner, "limit", "42", &expected),
        Err(ConfigError::Setting { .. })
    ));
    assert_eq!(store.revision(), expected);
    assert!(!fixture.config_dir().join("plugins").exists());
}

fn privacy_owner(fixture: &Fixture, id: &str, secret: bool) -> crikey_config::DiscoveredSchema {
    let package = fixture.config_dir().join("privacy-package");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("crikey.toml"), format!(
        "manifest-version = 1\n[plugin]\nid = \"{id}\"\nname = \"Privacy owner\"\nversion = \"1.0.0\"\nruntime = \"native\"\n[[configuration.field]]\nname = \"token\"\ntype = \"string\"\nsecret = {secret}\n[[configuration.field]]\nname = \"fresh\"\ntype = \"boolean\"\ndefault = false\n"
    )).unwrap();
    crikey_config::discover_package_schema(&package).unwrap().unwrap()
}

#[test]
fn privacy_survives_public_replacement_reload_and_config_only_restore() {
    let fixture = Fixture::new("privacy-replacement");
    let key = "plugins.native.privacy-owner.settings.token";
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"retained-private-canary\"\n");
    let secret = privacy_owner(&fixture, "privacy-owner", true);
    let mut store = fixture.load().unwrap();
    assert!(store.replace_discovered_schemas(&[secret]).is_empty());
    let metadata = fixture.config_dir().join(".configuration-privacy.json");
    assert!(!std::fs::read_to_string(&metadata)
        .unwrap()
        .contains("retained-private-canary"));
    let publication = store.configuration_snapshot();
    let own = publication
        .values_for(&PluginId("native.privacy-owner".into()))
        .unwrap();
    assert_eq!(
        own.get("token").map(String::as_str),
        Some("retained-private-canary"),
        "UI redaction must not alter the owning plugin's raw configuration"
    );
    assert!(!own.contains_key("was_private") && !own.contains_key("public_sha256"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&metadata).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let public = privacy_owner(&fixture, "privacy-owner", false);
    let mut replacement = store.reload_unregistered().unwrap();
    assert!(replacement
        .replace_discovered_schemas(&[public.clone()])
        .is_empty());
    assert_eq!(replacement.get(key), Some("retained-private-canary"));
    assert!(replacement.is_secret(key));
    assert_ne!(replacement.display_value(key), replacement.get(key));
    assert_eq!(
        replacement.display_value("plugins.native.privacy-owner.settings.fresh"),
        Some("false")
    );
    let reloaded = replacement.reload().unwrap();
    assert!(reloaded.is_secret(key));
    let mut restarted = fixture.load().unwrap();
    assert!(restarted.replace_discovered_schemas(&[public.clone()]).is_empty());
    assert!(restarted.is_secret(key));
    // Re-saving the retained private bytes is not declassification.
    restarted
        .commit_plugin_user(&public, "token", "retained-private-canary", &restarted.revision())
        .unwrap();
    assert!(restarted.is_secret(key));
    restarted
        .commit_plugin_user(&public, "token", "explicit-new-public", &restarted.revision())
        .unwrap();
    assert_eq!(restarted.display_value(key), Some("explicit-new-public"));
    let mut next_process = fixture.load().unwrap();
    assert!(next_process
        .replace_discovered_schemas(&[public.clone()])
        .is_empty());
    assert_eq!(next_process.display_value(key), Some("explicit-new-public"));
    next_process
        .commit_plugin_user(&public, "fresh", "true", &next_process.revision())
        .unwrap();
    assert_eq!(
        next_process.display_value(key),
        Some("explicit-new-public"),
        "an unrelated edit in the same canonical plugin file preserves legitimate consent"
    );
    next_process
        .commit_plugin_user(&public, "token", "explicit-new-public", &next_process.revision())
        .unwrap();
    assert_eq!(
        next_process.display_value(key),
        Some("explicit-new-public"),
        "re-saving an already authorized public value must preserve its consent"
    );
    // The old private global layer is still retained below the public plugin
    // layer. Reusing its bytes must not acquire a witness merely because the
    // current effective value was public.
    next_process
        .commit_plugin_user(
            &public,
            "token",
            "retained-private-canary",
            &next_process.revision(),
        )
        .unwrap();
    assert!(next_process.is_secret(key));
    next_process
        .commit_plugin_user(
            &public,
            "token",
            "explicit-newer-public",
            &next_process.revision(),
        )
        .unwrap();
    assert_eq!(next_process.display_value(key), Some("explicit-newer-public"));
    let watch = next_process.source_watch();
    // Restore only the value document, leaving the host's witness untouched.
    fixture.plugin_settings(
        "native.privacy-owner",
        "[settings]\ntoken = \"retained-private-canary\"\n",
    );
    assert!(watch.changed());
    let restored = next_process.reload().unwrap();
    assert_eq!(restored.get(key), Some("retained-private-canary"));
    assert!(restored.is_secret(key));
    assert_ne!(restored.display_value(key), restored.get(key));
    let mut restored_restart = fixture.load().unwrap();
    assert!(restored_restart.replace_discovered_schemas(&[public]).is_empty());
    assert!(restored_restart.is_secret(key));
    assert!(!std::fs::read_to_string(&metadata)
        .unwrap()
        .contains("retained-private-canary"));
}

#[test]
fn canonical_private_bytes_hidden_by_a_sibling_cannot_gain_a_public_witness() {
    // privacy-owner sorts before native.toml; ztool sorts after it. Each
    // writer gets an independent tree so one refusal cannot mask the other.
    for (id, private_in_canonical) in [("privacy-owner", true), ("ztool", false)] {
        for global_writer in [false, true] {
            let fixture = Fixture::new(&format!("privacy-raw-{id}-{global_writer}"));
            let plugin = format!("native.{id}");
            let key = format!("plugins.{plugin}.settings.token");
            let private = "retained-cell-canary";
            let shadow = "shadowing-value";
            let canonical_value = if private_in_canonical { private } else { shadow };
            let sibling_value = if private_in_canonical { shadow } else { private };
            fixture.plugin_settings(&plugin, &format!("[settings]\ntoken = \"{canonical_value}\"\n"));
            fixture.plugin_settings(
                "native",
                &format!("[{id}.settings]\ntoken = \"{sibling_value}\"\n"),
            );
            let secret = privacy_owner(&fixture, id, true);
            let mut store = fixture.load().unwrap();
            assert!(store.replace_discovered_schemas(&[secret]).is_empty());
            assert_eq!(store.get(&key), Some(shadow));
            let public = privacy_owner(&fixture, id, false);
            let mut replacement = store.reload_unregistered().unwrap();
            assert!(replacement
                .replace_discovered_schemas(&[public.clone()])
                .is_empty());
            if global_writer {
                replacement
                    .commit_user_global(&key, private, &replacement.revision())
                    .unwrap();
            } else {
                replacement
                    .commit_plugin_user(&public, "token", private, &replacement.revision())
                    .unwrap();
            }
            // Remove the formerly winning source to reveal the retained raw
            // private cell, regardless of which file the write targeted.
            fixture.remove_plugin_settings(if private_in_canonical { "native" } else { &plugin });
            let restored = replacement.reload().unwrap();
            assert_eq!(restored.get(&key), Some(private));
            assert!(restored.is_secret(&key), "{id}, global={global_writer}");
            assert_ne!(restored.display_value(&key), Some(private));
            let mut restarted = fixture.load().unwrap();
            assert!(restarted.replace_discovered_schemas(&[public.clone()]).is_empty());
            assert_eq!(restarted.get(&key), Some(private));
            assert!(restarted.is_secret(&key), "{id}, global={global_writer}");
            assert_ne!(restarted.display_value(&key), Some(private));
            restarted
                .commit_plugin_user(&public, "token", "genuinely-new-public", &restarted.revision())
                .unwrap();
            assert_eq!(restarted.display_value(&key), Some("genuinely-new-public"));
        }
    }
}

#[test]
fn retained_raw_aliases_and_new_profile_sources_cannot_declassify_private_values() {
    let key = "plugins.native.privacy-owner.settings.token";
    for global_writer in [false, true] {
        let fixture = Fixture::new(&format!("privacy-raw-alias-{global_writer}"));
        // Distinct valid TOML tables flatten to one key; the quoted table
        // wins, but the other raw cell still contains retained private bytes.
        fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"raw-alias-canary\"\n[plugins.\"native.privacy-owner\".settings]\ntoken = \"shadowing-value\"\n");
        let secret = privacy_owner(&fixture, "privacy-owner", true);
        let mut store = fixture.load().unwrap();
        assert!(store.replace_discovered_schemas(&[secret]).is_empty());
        assert_eq!(store.get(key), Some("shadowing-value"));
        let public = privacy_owner(&fixture, "privacy-owner", false);
        let mut replacement = store.reload_unregistered().unwrap();
        assert!(replacement
            .replace_discovered_schemas(&[public.clone()])
            .is_empty());
        if global_writer {
            replacement
                .commit_user_global(key, "raw-alias-canary", &replacement.revision())
                .unwrap();
        } else {
            replacement
                .commit_plugin_user(&public, "token", "raw-alias-canary", &replacement.revision())
                .unwrap();
        }
        let mut restarted = fixture.load().unwrap();
        assert!(restarted.replace_discovered_schemas(&[public]).is_empty());
        assert_eq!(restarted.get(key), Some("raw-alias-canary"));
        assert!(restarted.is_secret(key));
        assert_ne!(restarted.display_value(key), restarted.get(key));
    }
    let fixture = Fixture::new("privacy-new-profile-source");
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"initial-private-value\"\n");
    fixture.profile(
        "incoming",
        "[plugins.native.privacy-owner.settings]\ntoken = \"new-profile-canary\"\n",
    );
    fixture.profile("blank", "");
    let secret = privacy_owner(&fixture, "privacy-owner", true);
    let mut store = fixture.load().unwrap();
    assert!(store.replace_discovered_schemas(&[secret]).is_empty());
    let public = privacy_owner(&fixture, "privacy-owner", false);
    let mut replacement = store.reload_unregistered().unwrap();
    assert!(replacement
        .replace_discovered_schemas(&[public.clone()])
        .is_empty());
    replacement.set_user_global(crikey_config::KEY_PROFILE, "incoming");
    replacement.set_user_global(key, "new-profile-canary");
    replacement.save().unwrap();
    let mut restarted = fixture.load().unwrap();
    assert!(restarted.replace_discovered_schemas(&[public]).is_empty());
    assert_eq!(restarted.get(key), Some("new-profile-canary"));
    assert!(restarted.is_secret(key));
    assert_ne!(restarted.display_value(key), restarted.get(key));
    // Known raw private bytes must not have acquired a global-cell witness
    // hidden by the profile. A later fallback to that exact cell stays private.
    restarted
        .commit_user_global(crikey_config::KEY_PROFILE, "blank", &restarted.revision())
        .unwrap();
    assert_eq!(restarted.layer_of(key), Some(ConfigLayer::UserGlobal));
    assert_eq!(restarted.get(key), Some("new-profile-canary"));
    assert!(restarted.is_secret(key));
    assert_ne!(restarted.display_value(key), restarted.get(key));
}

#[test]
fn inactive_profile_credentials_stay_private_after_a_separate_profile_switch() {
    let plugin = "native.privacy-owner";
    let key = "plugins.native.privacy-owner.settings.token";
    let value = "inactive-profile-private-canary";
    for global_writer in [false, true] {
        let fixture = Fixture::new(&format!("privacy-inactive-profile-{global_writer}"));
        fixture.user_global("[launcher]\nprofile = \"a\"\n");
        fixture.profile(
            "a",
            &format!("[plugins.native.privacy-owner.settings]\ntoken = \"{value}\"\n"),
        );
        fixture.profile("b", "[launcher]\nshow-hints = true\n");
        // An inactive unreadable/non-file profile must not become a new
        // startup dependency merely to authorize a different canonical source.
        std::fs::create_dir_all(fixture.config_dir().join("profiles/unavailable.toml")).unwrap();
        let secret = privacy_owner(&fixture, "privacy-owner", true);
        let mut store = fixture.load().unwrap();
        assert!(store.replace_discovered_schemas(&[secret]).is_empty());
        assert_eq!(store.get(key), Some(value));
        assert!(store.is_secret(key));
        store
            .commit_user_global(crikey_config::KEY_PROFILE, "b", &store.revision())
            .unwrap();
        let public = privacy_owner(&fixture, "privacy-owner", false);
        let mut published = store.reload_unregistered().unwrap();
        assert!(published.replace_discovered_schemas(&[public.clone()]).is_empty());
        if global_writer {
            published
                .commit_user_global(key, value, &published.revision())
                .unwrap();
        } else {
            published
                .commit_plugin_user(&public, "token", value, &published.revision())
                .unwrap();
        }
        assert_eq!(
            published.display_value(key),
            Some(value),
            "the explicit canonical public write works"
        );
        published
            .commit_user_global("launcher.show-hints", "false", &published.revision())
            .unwrap();
        assert_eq!(
            published.display_value(key),
            Some(value),
            "unrelated atomic file replacement preserves consent"
        );
        // This is a separate builtin transaction, not the public-value save.
        published
            .commit_user_global(crikey_config::KEY_PROFILE, "a", &published.revision())
            .unwrap();
        if global_writer {
            assert!(
                published.is_secret(key),
                "profile A, not the global cell, now wins"
            );
            fixture.user_global("[launcher]\nprofile = \"a\"\n");
        } else {
            assert_eq!(
                published.display_value(key),
                Some(value),
                "the explicit plugin override still wins"
            );
            fixture.remove_plugin_settings(plugin);
        }
        let restored = published.reload().unwrap();
        assert_eq!(restored.layer_of(key), Some(ConfigLayer::Profile));
        assert_eq!(restored.get(key), Some(value));
        assert!(restored.is_secret(key));
        assert_ne!(restored.display_value(key), Some(value));
        let mut restarted = fixture.load().unwrap();
        assert!(restarted.replace_discovered_schemas(&[public]).is_empty());
        assert_eq!(restarted.layer_of(key), Some(ConfigLayer::Profile));
        assert_eq!(restarted.get(key), Some(value));
        assert!(restarted.is_secret(key));
        assert_ne!(restarted.display_value(key), Some(value));
        let sdk = restarted.configuration_snapshot();
        let own = sdk.values_for(&PluginId(plugin.into())).unwrap();
        assert_eq!(own.get("token").map(String::as_str), Some(value));
        assert!(!own.contains_key("public_source"));
    }
}

#[test]
fn matching_public_digest_never_authorizes_an_alias_sibling_session_or_default() {
    let key = "plugins.native.privacy-owner.settings.token";
    let value = "explicit-canonical-public";
    for global_writer in [false, true] {
        let origins: &[&str] = if global_writer {
            &["alias", "empty-alias", "sibling", "session", "default"]
        } else {
            &["alias", "sibling", "session", "default"]
        };
        for &origin in origins {
            for action in ["observe", "rewrite", "resave"] {
                let fixture = Fixture::new(&format!("privacy-origin-{global_writer}-{origin}-{action}"));
                fixture
                    .user_global("[plugins.native.privacy-owner.settings]\ntoken = \"old-private-value\"\n");
                let secret = privacy_owner(&fixture, "privacy-owner", true);
                let mut store = fixture.load().unwrap();
                assert!(store.replace_discovered_schemas(&[secret]).is_empty());
                let mut public = privacy_owner(&fixture, "privacy-owner", false);
                let mut published = store.reload_unregistered().unwrap();
                assert!(published.replace_discovered_schemas(&[public.clone()]).is_empty());
                if global_writer {
                    published
                        .commit_user_global(key, value, &published.revision())
                        .unwrap();
                } else {
                    published
                        .commit_plugin_user(&public, "token", value, &published.revision())
                        .unwrap();
                }
                assert_eq!(published.display_value(key), Some(value));
                match origin {
                    "alias" | "empty-alias" if global_writer => {
                        let table = if origin == "empty-alias" {
                            "\"\".plugins.native.privacy-owner.settings"
                        } else {
                            "plugins.\"native.privacy-owner\".settings"
                        };
                        fixture.user_global(&format!("[{table}]\ntoken = \"{value}\"\n"));
                    }
                    "alias" | "empty-alias" => {
                        fixture.plugin_settings(
                            "native.privacy-owner",
                            &format!("\"settings.token\" = \"{value}\"\n"),
                        );
                    }
                    "sibling" => fixture.plugin_settings(
                        "native",
                        &format!("[privacy-owner.settings]\ntoken = \"{value}\"\n"),
                    ),
                    "session" => {}
                    "default" => {
                        let path = public.package.join("crikey.toml");
                        let text = std::fs::read_to_string(&path).unwrap().replace(
                            "type = \"string\"\nsecret = false",
                            &format!("type = \"string\"\ndefault = \"{value}\"\nsecret = false"),
                        );
                        std::fs::write(&path, text).unwrap();
                        public = crikey_config::discover_package_schema(&public.package)
                            .unwrap()
                            .unwrap();
                        if global_writer {
                            fixture.user_global("");
                        } else {
                            fixture.remove_plugin_settings("native.privacy-owner");
                        }
                    }
                    _ => unreachable!(),
                }
                let overrides = if origin == "session" {
                    vec![(key.to_owned(), value.to_owned())]
                } else {
                    Vec::new()
                };
                let mut restarted =
                    ConfigStore::load_with_overrides(&fixture.directories(), None, &overrides).unwrap();
                assert!(restarted.replace_discovered_schemas(&[public.clone()]).is_empty());
                assert_eq!(
                    restarted.get(key),
                    Some(value),
                    "{origin}, global={global_writer}"
                );
                assert!(restarted.is_secret(key), "{origin}, global={global_writer}");
                assert_ne!(restarted.display_value(key), Some(value));
                match action {
                    "rewrite" if global_writer => restarted
                        .commit_user_global("launcher.show-hints", "false", &restarted.revision())
                        .unwrap(),
                    "rewrite" => restarted
                        .commit_plugin_user(&public, "fresh", "true", &restarted.revision())
                        .unwrap(),
                    "resave" if global_writer => restarted
                        .commit_user_global(key, value, &restarted.revision())
                        .unwrap(),
                    "resave" => restarted
                        .commit_plugin_user(&public, "token", value, &restarted.revision())
                        .unwrap(),
                    "observe" => {}
                    _ => unreachable!(),
                }
                assert_eq!(restarted.get(key), Some(value));
                assert!(
                    restarted.is_secret(key),
                    "{origin}/{action}, global={global_writer}"
                );
                let mut final_process =
                    ConfigStore::load_with_overrides(&fixture.directories(), None, &overrides).unwrap();
                assert!(final_process
                    .replace_discovered_schemas(&[public.clone()])
                    .is_empty());
                assert_eq!(final_process.get(key), Some(value));
                assert!(
                    final_process.is_secret(key),
                    "{origin}/{action}, global={global_writer}"
                );
                assert_ne!(final_process.display_value(key), Some(value));
                if origin == "sibling" && action == "rewrite" {
                    // A different winning file must not erase the legitimate
                    // canonical target's consent during an unrelated save.
                    fixture.remove_plugin_settings("native");
                    let revealed = final_process.reload().unwrap();
                    assert_eq!(revealed.display_value(key), Some(value));
                }
            }
        }
    }
}

#[test]
fn a_legacy_digest_without_source_is_masked_without_losing_private_history() {
    let fixture = Fixture::new("privacy-unbound-digest");
    let key = "plugins.native.privacy-owner.settings.token";
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"old-private-value\"\n");
    let secret = privacy_owner(&fixture, "privacy-owner", true);
    let mut store = fixture.load().unwrap();
    assert!(store.replace_discovered_schemas(&[secret]).is_empty());
    let public = privacy_owner(&fixture, "privacy-owner", false);
    let mut published = store.reload_unregistered().unwrap();
    assert!(published.replace_discovered_schemas(&[public.clone()]).is_empty());
    published
        .commit_plugin_user(&public, "token", "new-public-value", &published.revision())
        .unwrap();
    assert_eq!(published.display_value(key), Some("new-public-value"));
    let path = fixture.config_dir().join(".configuration-privacy.json");
    let mut document: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(document["fields"][key]["public_source"], "plugin-user");
    document["fields"][key]
        .as_object_mut()
        .unwrap()
        .remove("public_source");
    std::fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
    let mut restarted = fixture.load().unwrap();
    assert!(restarted.replace_discovered_schemas(&[public.clone()]).is_empty());
    assert_eq!(restarted.get(key), Some("new-public-value"));
    assert!(restarted.is_secret(key));
    restarted
        .commit_plugin_user(&public, "token", "fresh-public-value", &restarted.revision())
        .unwrap();
    assert_eq!(restarted.display_value(key), Some("fresh-public-value"));
}

#[test]
fn privacy_history_uses_the_canonical_last_settings_separator_for_real_plugin_ids() {
    for id in ["dev.settings.demo", "tools+notes", "dev..notes"] {
        let fixture = Fixture::new(&format!("privacy-supported-owner-{id}"));
        let plugin = format!("native.{id}");
        let key = format!("plugins.{plugin}.settings.token");
        fixture.user_global(&format!(
            "[plugins.\"{plugin}\".settings]\ntoken = \"owner-private-canary\"\n"
        ));
        let secret = privacy_owner(&fixture, id, true);
        assert_eq!(secret.plugin.0, plugin);
        let mut store = fixture.load().unwrap();
        assert!(store.replace_discovered_schemas(&[secret]).is_empty());
        assert_eq!(store.get(&key), Some("owner-private-canary"));
        assert!(store.is_secret(&key));
        let metadata =
            std::fs::read_to_string(fixture.config_dir().join(".configuration-privacy.json")).unwrap();
        assert!(metadata.contains(key.as_str()) && !metadata.contains("owner-private-canary"));
        // Filesystem-target safety is separate from owner identity: plus is a
        // normal safe filename component and remains editable.
        let private_owner = privacy_owner(&fixture, id, true);
        let mut editable = store.reload_unregistered().unwrap();
        assert!(editable
            .replace_discovered_schemas(&[private_owner.clone()])
            .is_empty());
        editable
            .commit_plugin_user(
                &private_owner,
                "token",
                "edited-private-canary",
                &editable.revision(),
            )
            .unwrap();
        assert!(editable.is_secret(&key));
        let public = privacy_owner(&fixture, id, false);
        let mut restarted = fixture.load().unwrap();
        assert!(restarted.replace_discovered_schemas(&[public]).is_empty());
        assert_eq!(restarted.get(&key), Some("edited-private-canary"));
        assert!(restarted.is_secret(&key));
        assert_ne!(restarted.display_value(&key), restarted.get(&key));
    }
}

#[test]
fn privacy_metadata_is_strict_bounded_and_revision_watched() {
    let fixture = Fixture::new("privacy-invalid");
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"metadata-private-canary\"\n");
    let owner = privacy_owner(&fixture, "privacy-owner", true);
    let mut store = fixture.load().unwrap();
    assert!(store.replace_discovered_schemas(&[owner]).is_empty());
    let path = fixture.config_dir().join(".configuration-privacy.json");
    let original = std::fs::read(&path).unwrap();
    let watch = store.source_watch();
    for invalid in [
        r#"{"version":2,"fields":{}}"#,
        r#"{"version":1,"fields":{"plugins.native.privacy-owner.settings.token":{"was_private":true},"plugins.native.privacy-owner.settings.token":{"was_private":false}}}"#,
        r#"{"version":1,"fields":{"plugins.native.privacy-owner.settings.token":{"was_private":true,"public_sha256":[1]}}}"#,
        r#"{"version":1,"fields":{},"unknown":"metadata-private-canary"}"#,
    ] {
        std::fs::write(&path, invalid).unwrap();
        assert!(watch.changed());
        let error = fixture.load().unwrap_err();
        assert!(matches!(error, ConfigError::Privacy { .. }));
        assert!(!error.to_string().contains("metadata-private-canary"));
        assert!(matches!(
            store.commit_user_global("launcher.value", "refused", &store.revision()),
            Err(ConfigError::Conflict)
        ));
    }
    std::fs::write(&path, vec![b' '; 1024 * 1024 + 1]).unwrap();
    assert!(matches!(fixture.load(), Err(ConfigError::Read { .. })));
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert!(matches!(fixture.load(), Err(ConfigError::Write { path: actual, .. }) if actual == path));
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, original).unwrap();
    let restored = fixture.load().unwrap();
    assert_eq!(
        restored.get("plugins.native.privacy-owner.settings.token"),
        Some("metadata-private-canary")
    );
    assert!(restored.is_secret("plugins.native.privacy-owner.settings.token"));
}

#[test]
fn retained_private_values_stay_redacted_in_replacement_validation_diagnostics() {
    let fixture = Fixture::new("privacy-validation-diagnostic");
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"diagnostic-private-canary\"\n");
    let old = privacy_owner(&fixture, "privacy-owner", true);
    let mut store = fixture.load().unwrap();
    assert!(store.replace_discovered_schemas(&[old.clone()]).is_empty());
    for (rule, declaration) in [
        (crikey_plugin_model::RULE_TYPE, "type = \"integer\""),
        (
            crikey_plugin_model::RULE_ALLOWED,
            "type = \"string\"\nallowed = [\"diagnostic-private-canary\", \"new-public-choice\"]",
        ),
    ] {
        if rule == crikey_plugin_model::RULE_ALLOWED {
            fixture.plugin_settings(
                "native.privacy-owner",
                "[settings]\ntoken = \"invalid-current-value\"\n",
            );
        }
        std::fs::write(old.package.join("crikey.toml"), format!(
            "manifest-version = 1\n[plugin]\nid = \"privacy-owner\"\nname = \"Privacy owner\"\nversion = \"2.0.0\"\nruntime = \"native\"\n[[configuration.field]]\nname = \"token\"\n{declaration}\nsecret = false\n"
        )).unwrap();
        let owner = crikey_config::discover_package_schema(&old.package)
            .unwrap()
            .unwrap();
        let mut restarted = fixture.load().unwrap();
        let errors = restarted.replace_discovered_schemas(&[owner]);
        assert!(errors
            .iter()
            .any(|error| matches!(error, ConfigError::Schema { violation, .. }
            if violation.field == "token" && violation.rule == rule)));
        for error in &errors {
            assert!(!error.to_string().contains("diagnostic-private-canary"));
            assert!(!format!("{error:?}").contains("diagnostic-private-canary"));
        }
        assert!(errors
            .iter()
            .any(|error| error.to_string().contains(crikey_plugin_model::REDACTED)));
        if rule == crikey_plugin_model::RULE_TYPE {
            assert_eq!(restarted.get("plugins.native.privacy-owner.settings.token"), None);
        } else {
            assert_eq!(
                restarted.get("plugins.native.privacy-owner.settings.token"),
                Some("diagnostic-private-canary")
            );
            assert!(restarted.is_secret("plugins.native.privacy-owner.settings.token"));
        }
        assert!(std::fs::read_to_string(restarted.config_path())
            .unwrap()
            .contains("diagnostic-private-canary"));
    }
}

#[test]
fn privacy_migration_preserves_public_visibility_and_refuses_known_history_loss() {
    let fixture = Fixture::new("privacy-initial-migration");
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"ordinary-public-value\"\n");
    let owner = privacy_owner(&fixture, "privacy-owner", false);
    let mut store = fixture.load().unwrap();
    assert!(store.replace_discovered_schemas(&[owner]).is_empty());
    let key = "plugins.native.privacy-owner.settings.token";
    let path = fixture.config_dir().join(".configuration-privacy.json");
    assert_eq!(store.display_value(key), Some("ordinary-public-value"));
    assert!(!path.exists(), "never-private public reads create no host file");
    assert!(
        !fixture.config_dir().join(".configuration-writer.lock").exists(),
        "never-private public reads require no writer lock"
    );
    store
        .commit_user_global(key, "new-public-value", &store.revision())
        .unwrap();
    assert_eq!(store.display_value(key), Some("new-public-value"));
    assert!(
        !path.exists(),
        "never-private public writes need no private history"
    );
    fixture.user_global("[plugins.native.privacy-owner.settings]\ntoken = \"manual-public-value\"\n");
    store = store.reload().unwrap();
    assert_eq!(store.display_value(key), Some("manual-public-value"));
    assert!(!path.exists());
    // Actual secret observation establishes history before later replacement.
    let secret = privacy_owner(&fixture, "privacy-owner", true);
    let mut observed = store.reload_unregistered().unwrap();
    assert!(observed.replace_discovered_schemas(&[secret]).is_empty());
    let backup = std::fs::read(&path).unwrap();
    let public = privacy_owner(&fixture, "privacy-owner", false);
    let mut replacement = observed.reload_unregistered().unwrap();
    assert!(replacement.replace_discovered_schemas(&[public]).is_empty());
    assert!(replacement.is_secret(key));
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(replacement.reload(), Err(ConfigError::Privacy { .. })));
    assert!(matches!(
        replacement.reload_unregistered(),
        Err(ConfigError::Privacy { .. })
    ));
    assert!(matches!(
        replacement.persist_privacy(),
        Err(ConfigError::Conflict)
    ));
    assert!(
        !path.exists(),
        "known history loss must not be replaced with empty metadata"
    );
    std::fs::write(&path, backup).unwrap();
    assert!(replacement.reload().unwrap().is_secret(key));
    assert_eq!(replacement.get(key), Some("manual-public-value"));
}

#[test]
fn plugin_enable_transaction_fresh_reads_concurrent_settings_and_retains_session() {
    let fixture = Fixture::new("plugin-enable-fresh-settings");
    fixture.user_global("[launcher]\nshow-hints = true\n");
    let mut package = fixture.load().unwrap();
    package.set_session_override("launcher.show-hints", "false");
    let mut settings = fixture.load().unwrap();
    settings
        .commit_user_global("launcher.command-home", "favorites", &settings.revision())
        .unwrap();
    package
        .commit_plugin_enabled(&PluginId("modern.example".into()), false)
        .unwrap();
    assert_eq!(package.get("launcher.command-home"), Some("favorites"));
    assert_eq!(package.get("launcher.show-hints"), Some("false"));
    assert_eq!(package.get("plugins.modern.example.enabled"), Some("false"));
    let disk = fixture.load().unwrap();
    assert_eq!(disk.get("launcher.command-home"), Some("favorites"));
    assert_eq!(disk.get("launcher.show-hints"), Some("true"));
    assert_eq!(disk.get("plugins.modern.example.enabled"), Some("false"));
}
