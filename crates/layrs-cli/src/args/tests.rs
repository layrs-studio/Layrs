use super::*;

#[test]
fn parses_init_with_name_and_path() {
    let cli =
        parse_args(["--json", "init", "Game Prototype", "--path", "D:/work/game"]).expect("parse");

    assert_eq!(
        cli,
        Cli {
            globals: GlobalFlags {
                json: true,
                space: None,
            },
            command: CliCommand::Init {
                name: "Game Prototype".to_string(),
                path: Some(PathBuf::from("D:/work/game"))
            }
        }
    );
}

#[test]
fn parses_diff_options() {
    let cli = parse_args(["diff", "step-123", "--stat", "--window", "20:40"]).expect("parse");

    assert_eq!(
        cli.command,
        CliCommand::Diff {
            step_id: Some("step-123".to_string()),
            stat: true,
            name_only: false,
            window: Some(Window {
                start: 20,
                limit: 40
            }),
        }
    );
}

#[test]
fn account_commands_alias_remote() {
    let cli = parse_args(["login", "--endpoint", "https://layrs.test"]).expect("parse");

    assert_eq!(
        cli.command,
        CliCommand::Remote {
            args: vec![
                "login".to_string(),
                "--endpoint".to_string(),
                "https://layrs.test".to_string()
            ]
        }
    );
    for command in ["whoami", "logout"] {
        assert_eq!(
            parse_args([command]).expect("parse").command,
            CliCommand::Remote {
                args: vec![command.to_string()]
            }
        );
    }
}

#[test]
fn parses_compact() {
    let cli = parse_args(["compact"]).expect("parse");
    assert_eq!(cli.command, CliCommand::Compact { resume: false });
    assert_eq!(
        parse_args(["compact", "--resume"]).unwrap().command,
        CliCommand::Compact { resume: true }
    );
    assert!(parse_args(["compact", "--delete-history"]).is_err());
    assert!(parse_args(["compact", "extra"]).is_err());
    assert_eq!(
        parse_args(["maintenance"]).unwrap().command,
        CliCommand::Maintenance
    );
    assert!(parse_args(["maintenance", "extra"]).is_err());
}

/// The command that a refused merge gives to record its conflicts.
#[test]
fn a_layer_named_as_a_command_of_weave_is_merged() {
    for name in ["status", "conflicts", "abort"] {
        let merge = parse_args(["weave", name, "--into", "main"]).unwrap();
        let CliCommand::Weave(merge) = merge.command else {
            panic!("{name}");
        };
        assert_eq!(merge.source.as_deref(), Some(name));
    }
}

#[test]
fn the_help_of_a_command_is_its_own_lines() {
    for asked in [
        &["help", "weave"][..],
        &["weave", "--help"],
        &["weave", "lea", "-h"],
        &["weave", "status", "--into", "main", "--help"],
        &["loom", "merge", "lea", "--into", "main", "--help"],
    ] {
        let CliCommand::Help { topic } = parse_args(asked.iter().copied()).unwrap().command else {
            panic!("{asked:?}");
        };
        let told = usage_of(&topic).unwrap();
        assert!(told.contains("layrs weave [ROOM]"), "{told}");
        assert!(!told.contains("layrs init"), "{told}");
    }
    let wrong = |args: &[&str]| usage_for(args.iter().map(|arg| arg.to_string()).collect());
    let told = wrong(&["--space", "DIR", "loom", "drop", "--wrong"]).unwrap();
    assert!(told.starts_with("Usage:\n  layrs room drop"), "{told}");
    assert!(!told.contains("layrs room new"), "{told}");
    assert_eq!(wrong(&["nothing"]), None);
}

/// Even if the file takes its place once `start` has looked, or once `root` has
/// for a path that can only be a folder.
#[test]
fn a_folder_replaced_by_a_file_is_refused() {
    use layrs_client_core::native_scm::NativeWorkspace;
    let project = crate::temp_dir::TempDir::new("args");
    NativeWorkspace::initialize(&*project, "Args").unwrap();
    let child = project.join("child");
    for given in ["child", "child/", "child/."] {
        std::fs::create_dir(&child).unwrap();
        let space = project.join(given);
        let cli = parse_args(["--space", space.to_str().unwrap(), "status"]).unwrap();
        let root = cli.root().unwrap();
        let start = cli.start(&root);
        NativeWorkspace::discover(&start).unwrap();
        std::fs::remove_dir(&child).unwrap();
        std::fs::write(&child, b"a file").unwrap();
        assert!(NativeWorkspace::discover(&start).is_err(), "{given}");
        let late = NativeWorkspace::discover(cli.start(&root));
        assert_eq!(late.is_ok(), given == "child", "{given}");
        std::fs::remove_file(&child).unwrap();
    }
}
