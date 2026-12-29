use super::*;
use std::os::unix::fs::symlink;

const EXE: &str = "/Applications/Meowoo & Co.app/Contents/MacOS/meowoo";

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let legacy = tmp.path().join("app.meowoo.plist");
    let xml = launchd_plist("app.meowoo", &[EXE, "--background"], "").unwrap();
    assert!(xml.contains("Meowoo &amp; Co.app"));
    fs::write(&legacy, xml).unwrap();
    (tmp, legacy)
}

#[test]
fn migrate_only_after_registration_and_never_register_twice() {
    let (tmp, old) = fixture();
    let mut calls = Vec::new();
    let result = apply(Action::Sync(true), Path::new(EXE), &old, |verb| {
        calls.push(verb.to_owned());
        assert!(old.exists());
        Ok(match verb {
            "sync" => Status::Missing,
            "legacy" | "enable" => Status::Enabled,
            _ => panic!("{verb}"),
        })
    });
    assert!(result.unwrap());
    assert_eq!(calls, ["sync", "legacy", "enable"]);
    assert!(!old.exists());
    for action in [Action::Sync(true), Action::Read(true), Action::Set(true)] {
        assert!(
            apply(action, Path::new(EXE), &old, |verb| {
                assert!(matches!(verb, "status" | "sync"));
                Ok(Status::Enabled)
            })
            .unwrap()
        );
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn migration_retries_after_failure_and_preserves_unapproved_items() {
    let (_tmp, old) = fixture();
    let original = fs::read(&old).unwrap();
    for response in [
        None,
        Some(Status::Approval),
        Some(Status::Disabled),
        Some(Status::Missing),
    ] {
        let result = apply(
            Action::Sync(true),
            Path::new(EXE),
            &old,
            |verb| match verb {
                "sync" => Ok(Status::Missing),
                "legacy" => Ok(Status::Enabled),
                "enable" => {
                    response.ok_or_else(|| std::io::Error::from(ErrorKind::TimedOut).into())
                }
                _ => panic!("{verb}"),
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&old).unwrap(), original);
    }
    let ok = apply(Action::Sync(true), Path::new(EXE), &old, |verb| {
        assert_eq!(verb, "sync");
        Ok(Status::Enabled)
    });
    assert!(ok.unwrap());
    assert!(!old.exists());
}

#[test]
fn respect_system_denial_missing_legacy_and_disabled_preference() {
    let (_tmp, old) = fixture();
    for (saved, legacy) in [
        (false, Status::Enabled),
        (true, Status::Approval),
        (true, Status::Disabled),
    ] {
        for action in [Action::Sync(saved), Action::Read(saved)] {
            assert!(
                !apply(action, Path::new(EXE), &old, |verb| {
                    Ok(match verb {
                        "sync" | "status" => Status::Missing,
                        "legacy" => legacy,
                        _ => panic!("{verb}"),
                    })
                })
                .unwrap()
            );
        }
        assert!(old.exists());
    }
    fs::remove_file(&old).unwrap();
    for status in [Status::Disabled, Status::Missing, Status::Approval] {
        assert!(
            !apply(Action::Sync(true), Path::new(EXE), &old, |verb| {
                assert_eq!(verb, "sync");
                Ok(status)
            })
            .unwrap()
        );
    }
    let denied = apply(Action::Set(true), Path::new(EXE), &old, |verb| {
        assert_eq!(verb, "status");
        Ok(Status::Approval)
    });
    assert!(matches!(denied, Err(LoginItemError::RequiresApproval)));
}

#[test]
fn only_an_interrupted_upgrade_can_retry_without_a_legacy_file() {
    let (_tmp, old) = fixture();
    fs::remove_file(&old).unwrap();
    let interrupted = Status::parse(b"interrupted\n").unwrap();
    for action in [Action::Sync(false), Action::Read(false)] {
        assert!(
            !apply(action, Path::new(EXE), &old, |verb| {
                assert!(matches!(verb, "sync" | "status"));
                Ok(interrupted)
            })
            .unwrap()
        );
    }
    assert!(
        apply(Action::Read(true), Path::new(EXE), &old, |verb| {
            assert_eq!(verb, "status");
            Ok(interrupted)
        })
        .is_err()
    );
    let mut calls = Vec::new();
    assert!(
        apply(Action::Sync(true), Path::new(EXE), &old, |verb| {
            calls.push(verb.to_owned());
            Ok(match verb {
                "sync" => interrupted,
                "enable" => Status::Enabled,
                _ => panic!("{verb}"),
            })
        })
        .unwrap()
    );
    assert_eq!(calls, ["sync", "enable"]);
}

#[test]
fn reading_is_passive_and_disable_is_idempotent() {
    let (_tmp, old) = fixture();
    assert!(
        apply(Action::Read(true), Path::new(EXE), &old, |verb| {
            assert_eq!(verb, "status");
            Ok(Status::Enabled)
        })
        .unwrap()
    );
    assert!(old.exists());
    assert!(
        apply(Action::Set(false), Path::new(EXE), &old, |_| Ok(
            Status::Enabled
        ))
        .is_err()
    );
    assert!(old.exists());
    for status in [Status::Disabled, Status::Missing] {
        assert!(
            !apply(Action::Set(false), Path::new(EXE), &old, |verb| {
                assert_eq!(verb, "disable");
                Ok(status)
            })
            .unwrap()
        );
        assert!(!old.exists());
    }
}

#[test]
fn changed_during_registration_rolls_back_only_the_new_agent() {
    let (tmp, old) = fixture();
    let replacement = tmp.path().join("replacement");
    fs::copy(&old, &replacement).unwrap();
    let mut rolled_back = false;
    let result = apply(Action::Sync(true), Path::new(EXE), &old, |verb| {
        Ok(match verb {
            "sync" => Status::Missing,
            "legacy" => Status::Enabled,
            "enable" => {
                fs::rename(&replacement, &old).unwrap();
                Status::Enabled
            }
            "disable" => {
                rolled_back = true;
                Status::Disabled
            }
            _ => panic!("{verb}"),
        })
    });
    assert!(result.is_err());
    assert!(rolled_back && old.exists());
}

#[test]
fn protects_links_and_unrecognized_files() {
    let (tmp, old) = fixture();
    let assert_rejected = |file: &Path, exe: &str| {
        assert!(
            !apply(Action::Set(false), Path::new(exe), file, |verb| {
                assert_eq!(verb, "disable");
                Ok(Status::Disabled)
            })
            .unwrap()
        );
        for action in [Action::Sync(true), Action::Set(true)] {
            assert!(
                apply(action, Path::new(exe), file, |_| panic!(
                    "unexpected service call"
                ))
                .is_err()
            );
            assert!(file.exists());
        }
    };
    assert_rejected(&old, "/Applications/Other.app/Contents/MacOS/meowoo");
    let link = tmp.path().join("alias");
    symlink(&old, &link).unwrap();
    assert_rejected(&link, EXE);
    let dir = tmp.path().join("linked-agents");
    symlink(tmp.path(), &dir).unwrap();
    assert_rejected(&dir.join("app.meowoo.plist"), EXE);
    let hard_link = tmp.path().join("duplicate");
    fs::hard_link(&old, &hard_link).unwrap();
    assert_rejected(&old, EXE);
    fs::remove_file(hard_link).unwrap();
    fs::write(&old, b"custom configuration").unwrap();
    assert_rejected(&old, EXE);
}

#[test]
fn legacy_io_failure_cannot_block_disabling_the_bundled_agent() {
    let (_tmp, file) = fixture();
    let invalid = file.join("app.meowoo.plist");
    assert!(matches!(
        legacy_id(&invalid, Path::new(EXE)),
        Err(LoginItemError::Io(_))
    ));
    let mut disabled = false;
    let result = apply(Action::Set(false), Path::new(EXE), &invalid, |verb| {
        assert_eq!(verb, "disable");
        disabled = true;
        Ok(Status::Disabled)
    });
    assert!(!result.unwrap());
    assert!(disabled && file.is_file());
}

#[test]
fn disable_accepts_legacy_removed_during_unregister() {
    let (_tmp, old) = fixture();
    assert!(
        !apply(Action::Set(false), Path::new(EXE), &old, |verb| {
            assert_eq!(verb, "disable");
            fs::remove_file(&old).unwrap();
            Ok(Status::Disabled)
        })
        .unwrap()
    );
}

#[test]
fn unknown_status_is_never_success_and_unbundled_tests_cannot_change_login_items() {
    for output in [b"".as_slice(), b"enabled extra", b"unknown"] {
        assert!(Status::parse(output).is_err());
    }
    assert_eq!(Status::parse(b"enabled\n").unwrap(), Status::Enabled);
    for value in [true, false] {
        assert!(matches!(
            set_launch_at_login(value),
            Err(LoginItemError::DisabledInDev)
        ));
    }
}
