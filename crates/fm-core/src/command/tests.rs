// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for the command registry.

use std::collections::HashSet;
use std::path::PathBuf;

use super::*;
use crate::fileops::TrashUri;

fn parse_invocation(tokens: &[&str]) -> Invocation {
    let tokens: Vec<String> = tokens.iter().map(|token| token.to_string()).collect();
    Invocation::parse(&tokens).expect("the test's tokens should parse")
}

fn check(caller: Caller, tokens: &[&str]) -> Result<CheckedCommand, CommandError> {
    let invocation = parse_invocation(tokens);
    Registry::new().validate(caller, &invocation)
}

// -------------------------------------------------------------------------
// The catalogue
// -------------------------------------------------------------------------

#[test]
fn the_v1_catalogue_has_every_reviewed_command_in_order() {
    let expected = [
        "app.quit",
        "app.disk-usage",
        "app.install-with-manager",
        "app.settings",
        "window.new",
        "window.close",
        "tab.new",
        "tab.close",
        "tab.close-selected",
        "tab.focus",
        "tab.move",
        "tab.open-in-new-window",
        "tab.open-in-own-tab",
        "tab.open-as-admin",
        "tab.leave-admin",
        "group.open",
        "group.split",
        "group.close",
        "group.rename",
        "group.add-tab",
        "split.add-column",
        "split.move-tile-left",
        "split.move-tile-right",
        "split.move-tile-up",
        "split.move-tile-down",
        "split.focus-left",
        "split.focus-right",
        "split.focus-up",
        "split.focus-down",
        "split.focus-previous",
        "split.focus-next",
        "nav.go",
        "nav.back",
        "nav.forward",
        "nav.up",
        "nav.refresh",
        "nav.focus-path",
        "search.open",
        "selection.all",
        "selection.none",
        "file.open",
        "file.properties",
        "file.open-with",
        "file.set-default-app",
        "file.open-as-admin",
        "file.delete-as-admin",
        "file.take-ownership",
        "file.copy-as-admin",
        "file.trash",
        "file.copy",
        "file.move",
        "file.compress",
        "file.extract",
        "file.rename",
        "file.new-folder",
        "file.new-file",
        "file.undo",
        "file.cut",
        "file.copy-to-clipboard",
        "file.paste",
        "trash.open",
        "trash.restore",
        "trash.empty",
        "trash.delete-permanently",
        "preview.edit",
        "preview.discard",
        "preview.save",
        "preview.save-as",
        "look.set-title-bar",
        "look.reopen-windows",
        "view.set-scale",
        "view.zoom-in",
        "view.zoom-out",
        "view.split-gap-larger",
        "view.split-gap-smaller",
        "view.split-gap-reset",
        "view.set-opacity",
        "view.toggle-sidebar",
        "view.toggle-section",
        "view.set-sort",
        "view.clear-folder-sort",
        "view.set-hidden",
        "view.toggle-hidden",
        "view.set-mode",
        "view.toggle-mode",
        "hotkey.set",
        "hotkey.remove",
        "hotkey.reset",
        "agent.set-enabled",
        "updates.set-enabled",
        "updates.check",
        "integration.set-show-in-folder",
        "integration.set-file-chooser",
        "pins.add",
        "pins.remove",
        "pins.move",
        "drive.mount",
        "drive.unmount",
        "drive.eject",
        "picker.accept",
        "picker.cancel",
    ];
    let actual: Vec<&str> = COMMANDS.iter().map(|spec| spec.name).collect();
    assert_eq!(actual, expected);
}

#[test]
fn names_are_unique() {
    let mut seen = HashSet::new();
    for spec in COMMANDS {
        assert!(seen.insert(spec.name), "duplicate command {}", spec.name);
    }
}

#[test]
fn names_are_area_dot_verb_in_lowercase_kebab_case() {
    for spec in COMMANDS {
        assert!(is_well_formed_name(spec.name), "bad name {}", spec.name);
    }

    assert!(!is_well_formed_name("nav"));
    assert!(!is_well_formed_name("Nav.go"));
    assert!(!is_well_formed_name("nav.Go"));
    assert!(!is_well_formed_name("nav..go"));
    assert!(!is_well_formed_name("nav.-go"));
    assert!(!is_well_formed_name("nav.go-"));
    assert!(!is_well_formed_name("nav.go--now"));
    assert!(!is_well_formed_name("nav.go_now"));
    assert!(is_well_formed_name("tab.close-selected"));
    assert!(is_well_formed_name("preview.save-as"));
}

#[test]
fn open_in_own_tab_is_a_no_argument_view_command_for_every_caller() {
    let registry = Registry::new();
    let spec = registry
        .command("tab.open-in-own-tab")
        .expect("the split-tile command exists");
    assert_eq!(spec.effect, Effect::View);
    assert!(!spec.undo);
    assert!(spec.arguments().is_empty());

    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let command = check(caller, &["tab.open-in-own-tab"]).unwrap_or_else(|error| {
            panic!("{caller} should be allowed to open a tile in its own tab: {error}")
        });
        assert_eq!(command.name(), "tab.open-in-own-tab");
        assert_eq!(command.effect(), Effect::View);
        assert!(command.arguments().is_empty());
        assert!(!command.undoable());

        let error = check(caller, &["tab.open-in-own-tab", "index=0"])
            .expect_err("the command takes no arguments");
        assert_eq!(error.command(), Some("tab.open-in-own-tab"));
        assert_eq!(error.argument(), Some("index"));
        assert!(matches!(error.kind(), CommandErrorKind::UnknownArgument));
    }
}

#[test]
fn summaries_are_one_non_empty_line() {
    for spec in COMMANDS {
        assert!(!spec.summary.is_empty(), "{} has no summary", spec.name);
        assert!(
            !spec.summary.contains('\n'),
            "{} has a multi-line summary",
            spec.name
        );
        assert_eq!(spec.summary.trim(), spec.summary, "{}", spec.name);
    }
}

#[test]
fn exactly_the_two_approved_permanent_commands_delete_permanently() {
    let mut approved = Vec::new();
    for spec in COMMANDS {
        if permanently_deletes(spec.name, spec.effect) {
            approved.push(spec.name);
        }
    }
    assert_eq!(
        approved,
        vec!["trash.empty", "trash.delete-permanently"],
        "only Kyle's two approved permanent-delete commands may exist"
    );

    assert!(permanently_deletes("trash.empty", Effect::Files));
    assert!(permanently_deletes(
        "trash.delete-permanently",
        Effect::Files
    ));
    assert!(permanently_deletes("file.delete", Effect::Files));
    assert!(permanently_deletes("file.remove", Effect::Files));
    assert!(!permanently_deletes("file.trash", Effect::Files));
    assert!(!permanently_deletes("pins.remove", Effect::Settings));
    // A differently named Trash deletion is still detected and would be
    // refused by the catalogue rule, not waved through as ordinary trashing.
    assert!(permanently_deletes("trash.delete", Effect::Files));
    assert!(!permanently_deletes(
        "trash.delete-permanently",
        Effect::View
    ));

    // Both approved commands are UI-only for every other caller, including a
    // dry run.
    for command in ["trash.empty", "trash.delete-permanently"] {
        assert!(caller_allowed(command, Effect::Files, Caller::Ui));
        for caller in [Caller::Hotkey, Caller::Cli, Caller::Agent] {
            assert!(!caller_allowed(command, Effect::Files, caller));
        }
    }
    for caller in [Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let error = check(caller, &["trash.empty"]).expect_err("only the UI may empty");
        assert_eq!(error.command(), Some("trash.empty"));
        assert_eq!(error.argument(), None);
        assert!(matches!(
            error.kind(),
            CommandErrorKind::ForbiddenCaller { caller: actual } if *actual == caller
        ));
        assert!(error.to_string().contains("may not run this command"));

        let error = check(
            caller,
            &["trash.delete-permanently", "items=trash:///a.txt"],
        )
        .expect_err("only the UI may delete selected items");
        assert_eq!(error.command(), Some("trash.delete-permanently"));
        assert_eq!(error.argument(), None);
        assert!(matches!(
            error.kind(),
            CommandErrorKind::ForbiddenCaller { caller: actual } if *actual == caller
        ));
        let dry = check(
            caller,
            &[
                "trash.delete-permanently",
                "items=trash:///a.txt",
                "dry-run=true",
            ],
        )
        .expect_err("even a dry run is refused");
        assert!(matches!(
            dry.kind(),
            CommandErrorKind::ForbiddenCaller { .. }
        ));
    }
    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        assert!(caller_allowed("file.trash", Effect::Files, caller));
    }
}

#[test]
fn the_automation_switch_is_ui_only_and_the_denied_handler_is_never_reached() {
    let spec = Registry::new()
        .command("agent.set-enabled")
        .expect("the approved switch exists");
    assert_eq!(spec.effect, Effect::Settings);
    assert!(!spec.undo);
    let argument = spec.argument("enabled").expect("a required bool");
    assert_eq!(argument.kind, ArgKind::Bool);
    assert_eq!(argument.presence, Presence::Required);
    assert!(argument.default.is_none());

    assert!(caller_allowed(
        "agent.set-enabled",
        Effect::Settings,
        Caller::Ui
    ));
    for caller in [Caller::Hotkey, Caller::Cli, Caller::Agent] {
        assert!(!caller_allowed(
            "agent.set-enabled",
            Effect::Settings,
            caller
        ));
        for value in ["true", "false"] {
            let mut handler = Recorder::new(Outcome::Done);
            let outcome = Registry::new().dispatch(
                caller,
                &parse_invocation(&["agent.set-enabled", &format!("enabled={value}")]),
                &mut handler,
            );
            assert!(matches!(outcome, Outcome::Error(_)), "{caller} {value}");
            assert!(handler.seen.is_empty(), "{caller} reached a handler");
        }
    }

    let mut handler = Recorder::new(Outcome::Done);
    let outcome = Registry::new().dispatch(
        Caller::Ui,
        &parse_invocation(&["agent.set-enabled", "enabled=false"]),
        &mut handler,
    );
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(handler.seen.len(), 1);
    assert!(check(Caller::Ui, &["agent.set-enabled"]).is_err());
    assert!(check(Caller::Ui, &["agent.set-enabled", "enabled=maybe"]).is_err());
}

#[test]
fn the_shortcut_editor_commands_are_ui_only_and_refused_for_every_other_caller() {
    let invocations = [
        vec!["hotkey.set", "accelerator=<Control>j", "command=nav.back"],
        vec!["hotkey.remove", "accelerator=<Alt>Left"],
        vec!["hotkey.reset"],
        vec!["hotkey.reset", "command=nav.back"],
    ];

    for tokens in &invocations {
        for caller in [Caller::Hotkey, Caller::Cli, Caller::Agent] {
            let mut handler = Recorder::new(Outcome::Done);
            let outcome = Registry::new().dispatch(caller, &parse_invocation(tokens), &mut handler);
            assert!(
                matches!(outcome, Outcome::Error(_)),
                "{caller} ran {tokens:?}"
            );
            assert!(
                handler.seen.is_empty(),
                "{caller} reached the handler for {tokens:?}"
            );
        }

        let mut handler = Recorder::new(Outcome::Done);
        let outcome = Registry::new().dispatch(Caller::Ui, &parse_invocation(tokens), &mut handler);
        assert_eq!(outcome, Outcome::Done, "{tokens:?}");
        assert_eq!(handler.seen.len(), 1, "{tokens:?}");
    }

    // The arguments are required where they describe the change.
    assert!(check(Caller::Ui, &["hotkey.set", "accelerator=F6"]).is_err());
    assert!(check(Caller::Ui, &["hotkey.set", "command=nav.back"]).is_err());
    assert!(check(Caller::Ui, &["hotkey.remove"]).is_err());
    assert!(check(Caller::Ui, &["hotkey.reset", "command="]).is_err());
}

#[test]
fn the_file_chooser_switch_is_ui_only_and_refused_for_every_other_caller() {
    let tokens = ["integration.set-file-chooser", "enabled=true"];

    for caller in [Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let mut handler = Recorder::new(Outcome::Done);
        let outcome = Registry::new().dispatch(caller, &parse_invocation(&tokens), &mut handler);
        assert!(
            matches!(outcome, Outcome::Error(_)),
            "{caller} switched the desktop's dialogs"
        );
        assert!(
            handler.seen.is_empty(),
            "{caller} reached the handler for the file-chooser switch"
        );
    }

    let mut handler = Recorder::new(Outcome::Done);
    let outcome = Registry::new().dispatch(Caller::Ui, &parse_invocation(&tokens), &mut handler);
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(handler.seen.len(), 1);

    // The boolean is required and must be a boolean.
    assert!(check(Caller::Ui, &["integration.set-file-chooser"]).is_err());
    assert!(check(Caller::Ui, &["integration.set-file-chooser", "enabled=yes"]).is_err());
}

#[test]
fn reopen_windows_is_ui_only_and_refused_for_every_other_caller() {
    let name = "look.reopen-windows";
    let spec = Registry::new().command(name).expect("the reopen command");
    assert_eq!(spec.effect, Effect::Settings);
    assert!(!spec.undo);
    assert!(spec.arguments().is_empty());

    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let expected = caller == Caller::Ui;
        assert_eq!(
            caller_allowed(name, spec.effect, caller),
            expected,
            "{caller}"
        );
    }
}

#[test]
fn bindable_commands_take_no_required_argument_and_a_hotkey_may_run_them() {
    let bindable = bindable_commands();
    assert!(!bindable.is_empty());

    for name in &bindable {
        let spec = Registry::new()
            .command(name)
            .unwrap_or_else(|| panic!("{name} is not in the catalogue"));
        assert!(
            spec.arguments
                .iter()
                .all(|argument| argument.presence != Presence::Required),
            "{name} takes a required argument"
        );
        assert!(
            caller_allowed(name, spec.effect, Caller::Hotkey),
            "{name} is refused for a hotkey"
        );
        assert!(
            !name.starts_with("hotkey."),
            "{name} is one of the editor's own commands"
        );
    }

    // Excluded because the handler only accepts the UI.
    for name in [
        "tab.open-as-admin",
        "tab.leave-admin",
        "file.open-with",
        "file.open-as-admin",
        "updates.check",
    ] {
        assert!(!is_bindable(name), "{name} is UI-only at its handler");
    }
    // Excluded because it needs an argument or is UI-only at the registry.
    // Excluded because only the file chooser answers them, with its own keys.
    for name in ["picker.accept", "picker.cancel"] {
        assert!(!is_bindable(name), "{name} belongs to the file chooser");
    }
    for name in ["tab.focus", "nav.go", "agent.set-enabled", "file.new-file"] {
        assert!(!is_bindable(name), "{name} is not a bindable command");
    }
    for name in [
        "nav.back",
        "app.settings",
        "file.properties",
        "file.trash",
        "pins.add",
    ] {
        assert!(is_bindable(name), "{name} should be bindable");
    }
}

#[test]
fn update_commands_are_system_commands_and_the_ui_reaches_their_handler() {
    let set = Registry::new()
        .command("updates.set-enabled")
        .expect("the approved switch exists");
    assert_eq!(set.effect, Effect::System);
    assert!(!set.undo);
    let argument = set.argument("enabled").expect("a required bool");
    assert_eq!(argument.kind, ArgKind::Bool);
    assert_eq!(argument.presence, Presence::Required);

    let check_spec = Registry::new()
        .command("updates.check")
        .expect("the approved check exists");
    assert_eq!(check_spec.effect, Effect::System);
    assert!(!check_spec.undo);
    assert!(check_spec.arguments().is_empty());

    // The registry accepts the Settings UI. The local socket refuses every
    // System effect before dispatch, which is what keeps these UI-only.
    assert!(caller_allowed(
        "updates.set-enabled",
        Effect::System,
        Caller::Ui
    ));
    assert!(caller_allowed("updates.check", Effect::System, Caller::Ui));

    for tokens in [
        vec!["updates.set-enabled", "enabled=true"],
        vec!["updates.set-enabled", "enabled=false"],
        vec!["updates.check"],
    ] {
        let mut handler = Recorder::new(Outcome::Done);
        let outcome =
            Registry::new().dispatch(Caller::Ui, &parse_invocation(&tokens), &mut handler);
        assert_eq!(outcome, Outcome::Done, "{tokens:?}");
        assert_eq!(handler.seen.len(), 1, "{tokens:?}");
    }

    assert!(check(Caller::Ui, &["updates.set-enabled"]).is_err());
    assert!(check(Caller::Ui, &["updates.set-enabled", "enabled=maybe"]).is_err());
}

#[test]
fn show_in_folder_is_a_system_command_the_ui_reaches() {
    let spec = Registry::new()
        .command("integration.set-show-in-folder")
        .expect("the approved switch exists");
    assert_eq!(spec.effect, Effect::System);
    assert!(!spec.undo);
    let argument = spec.argument("enabled").expect("a required bool");
    assert_eq!(argument.kind, ArgKind::Bool);
    assert_eq!(argument.presence, Presence::Required);
    assert!(argument.default.is_none());

    // The registry accepts the Settings UI. The local socket refuses every
    // System effect before dispatch, which is what keeps this UI-only, the
    // same rule the update commands use.
    assert!(caller_allowed(
        "integration.set-show-in-folder",
        Effect::System,
        Caller::Ui
    ));
    for value in ["true", "false"] {
        let mut handler = Recorder::new(Outcome::Done);
        let outcome = Registry::new().dispatch(
            Caller::Ui,
            &parse_invocation(&[
                "integration.set-show-in-folder",
                &format!("enabled={value}"),
            ]),
            &mut handler,
        );
        assert_eq!(outcome, Outcome::Done, "enabled={value}");
        assert_eq!(handler.seen.len(), 1, "enabled={value}");
    }

    assert!(check(Caller::Ui, &["integration.set-show-in-folder"]).is_err());
    assert!(
        check(
            Caller::Ui,
            &["integration.set-show-in-folder", "enabled=maybe"]
        )
        .is_err()
    );
}

#[test]
fn open_as_admin_is_a_system_command_with_the_selection_argument() {
    let spec = Registry::new()
        .command("file.open-as-admin")
        .expect("the approved command exists");
    assert_eq!(spec.effect, Effect::System);
    assert!(!spec.undo);
    let argument = spec.argument("paths").expect("a paths argument");
    assert_eq!(argument.kind, ArgKind::Paths);
    assert_eq!(
        argument.presence,
        Presence::Context(ContextSource::Selection)
    );

    // The registry accepts the UI. The socket refuses every System effect
    // before dispatch, and the CLI speaks to Gimbal over that socket, so this
    // command is never available to automation.
    assert!(caller_allowed(
        "file.open-as-admin",
        Effect::System,
        Caller::Ui
    ));
    assert!(check(Caller::Ui, &["file.open-as-admin"]).is_ok());
    assert!(
        check(
            Caller::Ui,
            &["file.open-as-admin", "paths=/tmp/root-owned.txt"]
        )
        .is_ok()
    );
}

#[test]
fn administrator_tab_commands_are_ui_only_and_take_one_folder() {
    for name in ["tab.open-as-admin", "tab.leave-admin"] {
        let spec = Registry::new().command(name).expect("the reviewed command");
        assert_eq!(spec.effect, Effect::System);
        assert!(!spec.undo);
        assert!(caller_allowed(name, Effect::System, Caller::Ui));
        // The socket refuses every System effect before dispatch; the CLI
        // speaks to Gimbal through that socket, so neither can run this.
    }

    assert!(check(Caller::Ui, &["tab.open-as-admin", "path=/etc"]).is_ok());
    assert!(check(Caller::Ui, &["tab.open-as-admin"]).is_err());
    assert!(check(Caller::Ui, &["tab.leave-admin"]).is_ok());
    assert!(check(Caller::Ui, &["tab.leave-admin", "path=/etc"]).is_err());
}

#[test]
fn open_with_and_set_default_app_are_system_commands_with_their_arguments() {
    let open_with = Registry::new()
        .command("file.open-with")
        .expect("the approved Open With command exists");
    assert_eq!(open_with.effect, Effect::System);
    assert!(!open_with.undo);
    let app = open_with.argument("app").expect("an app argument");
    assert_eq!(app.kind, ArgKind::Text);
    assert_eq!(app.presence, Presence::Optional);
    let paths = open_with.argument("paths").expect("a paths argument");
    assert_eq!(paths.kind, ArgKind::Paths);
    assert_eq!(paths.presence, Presence::Context(ContextSource::Selection));

    let set_default = Registry::new()
        .command("file.set-default-app")
        .expect("the approved default command exists");
    assert_eq!(set_default.effect, Effect::System);
    assert!(!set_default.undo);
    assert_eq!(set_default.arguments.len(), 2);
    for name in ["app", "type"] {
        let argument = set_default.argument(name).expect("a required argument");
        assert_eq!(argument.kind, ArgKind::Text);
        assert_eq!(argument.presence, Presence::Required);
        assert!(argument.default.is_none());
    }

    // The registry accepts the window and the chooser. The local socket
    // refuses every System effect before dispatch, and the CLI speaks to
    // Gimbal over that socket, so neither command is available to automation.
    for name in ["file.open-with", "file.set-default-app"] {
        assert!(caller_allowed(name, Effect::System, Caller::Ui));
    }

    assert!(
        check(
            Caller::Ui,
            &[
                "file.open-with",
                "app=org.kde.kate.desktop",
                "paths=/tmp/a.txt",
            ]
        )
        .is_ok()
    );
    // The item menu omits `app`: the handler opens the submenu instead.
    assert!(check(Caller::Ui, &["file.open-with", "paths=/tmp/a.txt"]).is_ok());
    assert!(
        check(
            Caller::Ui,
            &[
                "file.set-default-app",
                "app=org.kde.kate.desktop",
                "type=text/plain",
            ]
        )
        .is_ok()
    );

    // The default change requires both the application and the type.
    assert!(check(Caller::Ui, &["file.set-default-app"]).is_err());
    assert!(
        check(
            Caller::Ui,
            &["file.set-default-app", "app=org.kde.kate.desktop"]
        )
        .is_err()
    );
    assert!(check(Caller::Ui, &["file.set-default-app", "type=text/plain"]).is_err());
}

#[test]
fn properties_and_settings_are_ui_only_with_the_reviewed_caller_rules() {
    let properties = Registry::new()
        .command("file.properties")
        .expect("the Properties command exists");
    assert_eq!(properties.effect, Effect::System);
    assert!(!properties.undo);
    let paths = properties.argument("paths").expect("a paths argument");
    assert_eq!(paths.kind, ArgKind::Paths);
    assert_eq!(paths.presence, Presence::Context(ContextSource::Selection));

    let settings = Registry::new()
        .command("app.settings")
        .expect("the Settings command exists");
    assert_eq!(settings.effect, Effect::System);
    assert!(!settings.undo);
    assert!(settings.arguments().is_empty());

    // The window and the <Alt>Return hotkey may show Properties. The socket
    // refuses every System effect, and the CLI speaks to Gimbal through that
    // socket, so automation never reaches either handler.
    assert!(caller_allowed(
        "file.properties",
        Effect::System,
        Caller::Ui
    ));
    assert!(caller_allowed(
        "file.properties",
        Effect::System,
        Caller::Hotkey
    ));
    assert!(caller_allowed("app.settings", Effect::System, Caller::Ui));

    assert!(
        check(
            Caller::Ui,
            &["file.properties", "paths=/tmp/a.txt", "paths=/tmp/b.txt"]
        )
        .is_ok()
    );
    assert!(check(Caller::Hotkey, &["file.properties"]).is_ok());
    assert!(check(Caller::Ui, &["app.settings"]).is_ok());
    assert!(check(Caller::Ui, &["app.settings", "path=/tmp"]).is_err());

    for name in ["file.properties", "app.settings"] {
        let mut handler = Recorder::new(Outcome::Done);
        let outcome =
            Registry::new().dispatch(Caller::Ui, &parse_invocation(&[name]), &mut handler);
        assert_eq!(outcome, Outcome::Done, "{name}");
        assert_eq!(handler.seen.len(), 1, "{name}");
    }
}

#[test]
fn picker_answers_refuse_the_cli_and_agent_before_any_handler() {
    // The two answers a visible dialog can give are UI/Hotkey-only: a CLI
    // call or an agent could otherwise answer a dialog the user is reading.
    assert_eq!(PICKER_COMMANDS, &["picker.accept", "picker.cancel"]);
    for name in PICKER_COMMANDS {
        let spec = Registry::new().command(name).expect("a picker command");
        assert_eq!(spec.effect, Effect::View, "{name} changes no file");
        assert!(spec.arguments.is_empty(), "{name} takes no arguments");

        assert!(caller_allowed(name, Effect::View, Caller::Ui));
        assert!(caller_allowed(name, Effect::View, Caller::Hotkey));
        assert!(!caller_allowed(name, Effect::View, Caller::Cli));
        assert!(!caller_allowed(name, Effect::View, Caller::Agent));

        for caller in [Caller::Cli, Caller::Agent] {
            let mut handler = Recorder::new(Outcome::Done);
            let outcome =
                Registry::new().dispatch(caller, &parse_invocation(&[name]), &mut handler);
            assert!(matches!(outcome, Outcome::Error(_)), "{name} via {caller}");
            assert!(handler.seen.is_empty(), "{name} reached a handler");
        }

        let mut handler = Recorder::new(Outcome::Done);
        let outcome =
            Registry::new().dispatch(Caller::Ui, &parse_invocation(&[name]), &mut handler);
        assert_eq!(outcome, Outcome::Done, "{name}");
        assert_eq!(handler.seen.len(), 1, "{name}");
    }
}

#[test]
fn preview_editing_commands_refuse_the_cli_and_agent_before_any_handler() {
    for command in PREVIEW_EDITING_COMMANDS {
        assert!(caller_allowed(command, Effect::View, Caller::Ui));
        assert!(caller_allowed(command, Effect::View, Caller::Hotkey));
        assert!(!caller_allowed(command, Effect::Files, Caller::Cli));
        assert!(!caller_allowed(command, Effect::Files, Caller::Agent));

        for caller in [Caller::Cli, Caller::Agent] {
            let mut handler = Recorder::new(Outcome::Done);
            let outcome =
                Registry::new().dispatch(caller, &parse_invocation(&[command]), &mut handler);
            assert!(
                matches!(outcome, Outcome::Error(_)),
                "{command} via {caller}"
            );
            assert!(handler.seen.is_empty(), "{command} reached a handler");
        }
    }

    let mut handler = Recorder::new(Outcome::Done);
    let outcome = Registry::new().dispatch(
        Caller::Ui,
        &parse_invocation(&["preview.edit"]),
        &mut handler,
    );
    assert_eq!(outcome, Outcome::Done);
    assert_eq!(handler.seen.len(), 1);

    // Save As keeps its explicit path argument; no optional implicit variant.
    assert!(
        check(Caller::Ui, &["preview.save-as"]).is_err(),
        "preview.save-as must require its path"
    );
    assert!(check(Caller::Ui, &["preview.save-as", "path=/tmp/new.txt"]).is_ok());
}

#[test]
fn every_files_command_gets_exactly_one_dry_run_added_by_the_registry() {
    for spec in COMMANDS {
        let arguments = spec.arguments();
        assert!(
            spec.arguments.iter().all(|arg| arg.name != "dry-run"),
            "{} lists dry-run in its own table",
            spec.name
        );

        let dry_run = arguments
            .iter()
            .filter(|argument| argument.name == "dry-run")
            .copied()
            .collect::<Vec<&ArgSpec>>();

        if spec.effect == Effect::Files {
            assert_eq!(dry_run.len(), 1, "{} needs one dry-run", spec.name);
            let argument = dry_run[0];
            assert_eq!(argument.kind, ArgKind::Bool, "{}", spec.name);
            assert_eq!(argument.presence, Presence::Optional, "{}", spec.name);
            assert_eq!(argument.default, Some("false"), "{}", spec.name);
        } else {
            assert!(dry_run.is_empty(), "{} must not take dry-run", spec.name);
        }
    }
}

#[test]
fn undo_is_only_offered_on_files_commands() {
    for spec in COMMANDS {
        if spec.undo {
            assert_eq!(spec.effect, Effect::Files, "{}", spec.name);
        }
    }
}

#[test]
fn argument_names_are_unique_within_a_command() {
    for spec in COMMANDS {
        let mut seen = HashSet::new();
        for argument in spec.arguments() {
            assert!(
                seen.insert(argument.name),
                "{} repeats argument {}",
                spec.name,
                argument.name
            );
        }
    }
}

#[test]
fn argument_kinds_are_sane() {
    for spec in COMMANDS {
        for argument in spec.arguments() {
            match argument.kind {
                ArgKind::Int { min, max } => assert!(min <= max, "{}", spec.name),
                ArgKind::Number { min, max, step } => {
                    assert!(min <= max, "{}", spec.name);
                    if let Some(step) = step {
                        assert!(step > 0, "{}", spec.name);
                    }
                }
                ArgKind::Choice(values) => {
                    assert!(!values.is_empty(), "{}", spec.name);
                    let mut seen = HashSet::new();
                    for value in values {
                        assert!(seen.insert(value), "{} repeats choice {}", spec.name, value);
                    }
                }
                ArgKind::Path
                | ArgKind::Paths
                | ArgKind::TrashItems
                | ArgKind::Bool
                | ArgKind::Text => {}
            }
        }
    }
}

// -------------------------------------------------------------------------
// Argument kinds
// -------------------------------------------------------------------------

#[test]
fn path_must_be_absolute_and_stays_as_given() {
    let command = check(Caller::Ui, &["nav.go", "path=/tmp/a b"]).expect("valid path");
    assert_eq!(
        command.get("path"),
        Some(&Value::Path(PathBuf::from("/tmp/a b")))
    );

    for text in ["relative/path", "~/Documents", ""] {
        let token = format!("path={text}");
        let error = check(Caller::Ui, &["nav.go", token.as_str()]).expect_err("must refuse");
        assert_eq!(error.argument(), Some("path"));
        assert!(
            matches!(error.kind(), CommandErrorKind::BadValue { .. }),
            "{text}"
        );
        assert!(error.to_string().contains("absolute"));
    }
}

#[test]
fn repeated_paths_keys_make_a_list_in_input_order() {
    let command = check(
        Caller::Ui,
        &["file.copy", "paths=/tmp/a", "paths=/tmp/b", "to=/tmp/c"],
    )
    .expect("valid copy");
    assert_eq!(
        command.get("paths"),
        Some(&Value::Paths(vec![
            PathBuf::from("/tmp/a"),
            PathBuf::from("/tmp/b")
        ]))
    );
}

#[test]
fn trash_restore_takes_repeated_validated_item_uris() {
    let command = check(
        Caller::Cli,
        &[
            "trash.restore",
            "items=trash:///one.txt",
            "items=trash:///a%20b.txt",
        ],
    )
    .expect("the CLI may name explicit trash items");
    assert_eq!(
        command.get("items"),
        Some(&Value::TrashItems(vec![
            TrashUri::parse("trash:///one.txt").unwrap(),
            TrashUri::parse("trash:///a%20b.txt").unwrap(),
        ]))
    );
    assert_eq!(
        command.to_string(),
        "trash.restore items=trash:///one.txt items=trash:///a%20b.txt dry-run=false"
    );

    for bad in [
        "items=trash:///",
        "items=file:///tmp/a",
        "items=trash:///../a",
        "items=trash:///a%2Fb",
        "items=trash:///a%zz",
    ] {
        let error = check(Caller::Ui, &["trash.restore", bad]).expect_err("invalid item URI");
        assert_eq!(error.argument(), Some("items"));
        assert!(
            matches!(error.kind(), CommandErrorKind::BadValue { .. }),
            "{bad}"
        );
    }
}

#[test]
fn an_empty_trash_takes_only_its_registry_dry_run() {
    let command = check(Caller::Ui, &["trash.empty", "dry-run=true"]).expect("UI dry run");
    assert!(command.dry_run());
    let error = check(Caller::Ui, &["trash.empty", "path=/"]).expect_err("no path argument");
    assert!(matches!(error.kind(), CommandErrorKind::UnknownArgument));
}

#[test]
fn selected_permanent_deletion_requires_valid_trash_item_uris() {
    let command = check(
        Caller::Ui,
        &[
            "trash.delete-permanently",
            "items=trash:///one.txt",
            "items=trash:///a%20b.txt",
            "dry-run=true",
        ],
    )
    .expect("the UI may name explicit validated Trash items");
    assert_eq!(
        command.get("items"),
        Some(&Value::TrashItems(vec![
            TrashUri::parse("trash:///one.txt").unwrap(),
            TrashUri::parse("trash:///a%20b.txt").unwrap(),
        ]))
    );
    assert!(command.dry_run());

    // There is no empty-list meaning, no implicit all-items or root fallback.
    let error = check(Caller::Ui, &["trash.delete-permanently"]).expect_err("items are required");
    assert_eq!(error.argument(), Some("items"));
    assert!(matches!(error.kind(), CommandErrorKind::MissingArgument));

    for bad in [
        "items=",
        "items=trash:///",
        "items=file:///tmp/a",
        "items=trash:///../a",
        "items=trash:///a%2Fb",
        "items=trash:///a%zz",
    ] {
        let error = check(Caller::Ui, &["trash.delete-permanently", bad])
            .expect_err("only a validated item URI is accepted");
        assert_eq!(error.command(), Some("trash.delete-permanently"));
        assert_eq!(error.argument(), Some("items"));
        assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
    }

    let error = check(
        Caller::Ui,
        &["trash.delete-permanently", "items=trash:///a.txt", "path=/"],
    )
    .expect_err("no extra bypass argument");
    assert!(matches!(error.kind(), CommandErrorKind::UnknownArgument));
}

#[test]
fn int_accepts_the_range_and_rejects_bad_and_out_of_range_values() {
    let command = check(Caller::Ui, &["tab.focus", "index=0"]).expect("zero is allowed");
    assert_eq!(command.get("index"), Some(&Value::Int(0)));

    let command = check(Caller::Ui, &["tab.focus", "index=12"]).expect("twelve is allowed");
    assert_eq!(command.get("index"), Some(&Value::Int(12)));

    let error = check(Caller::Ui, &["tab.focus", "index=-1"]).expect_err("negative is refused");
    assert!(matches!(error.kind(), CommandErrorKind::OutOfRange { .. }));

    let error = check(Caller::Ui, &["tab.focus", "index=two"]).expect_err("text is refused");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
}

#[test]
fn scale_accepts_the_step_edges_and_refuses_off_step_and_out_of_range() {
    for (text, hundredths) in [
        ("0.5", 50),
        ("0.50", 50),
        ("0.55", 55),
        ("1", 100),
        ("1.0", 100),
    ] {
        let token = format!("scale={text}");
        let command = check(Caller::Ui, &["view.set-scale", token.as_str()])
            .unwrap_or_else(|error| panic!("{text} should be valid: {error}"));
        assert_eq!(
            command.get("scale"),
            Some(&Value::Number(Number::from_hundredths(hundredths))),
            "{text}"
        );
    }

    let error = check(Caller::Ui, &["view.set-scale", "scale=0.57"]).expect_err("off step");
    assert!(
        matches!(error.kind(), CommandErrorKind::OffStep { .. }),
        "0.57 should be off step"
    );
    assert!(error.to_string().contains("off the 0.05 step"));

    // The range is 0.50..2.00 since Kyle doubled the top (Nov 29, 2026).
    for text in ["0.45", "2.05"] {
        let token = format!("scale={text}");
        let error = check(Caller::Ui, &["view.set-scale", token.as_str()]).expect_err("range");
        assert!(
            matches!(error.kind(), CommandErrorKind::OutOfRange { .. }),
            "{text} should be out of range"
        );
    }
}

#[test]
fn opacity_is_a_number_without_a_step() {
    let command = check(Caller::Ui, &["view.set-opacity", "opacity=0.85"]).expect("valid opacity");
    assert_eq!(
        command.get("opacity"),
        Some(&Value::Number(Number::from_hundredths(85)))
    );

    let error = check(Caller::Ui, &["view.set-opacity", "opacity=0.851"]).expect_err("too precise");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));

    let error = check(Caller::Ui, &["view.set-opacity", "opacity=1.1"]).expect_err("too large");
    assert!(matches!(error.kind(), CommandErrorKind::OutOfRange { .. }));
}

#[test]
fn bool_accepts_true_and_false_only() {
    let command =
        check(Caller::Ui, &["file.trash", "paths=/tmp/x", "dry-run=true"]).expect("valid dry run");
    assert_eq!(command.get("dry-run"), Some(&Value::Bool(true)));
    assert!(command.dry_run());

    let command = check(Caller::Ui, &["file.trash", "paths=/tmp/x", "dry-run=false"])
        .expect("valid ordinary run");
    assert_eq!(command.get("dry-run"), Some(&Value::Bool(false)));
    assert!(!command.dry_run());

    let error = check(Caller::Ui, &["file.trash", "paths=/tmp/x", "dry-run=yes"])
        .expect_err("yes is not a bool");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
}

#[test]
fn a_files_command_defaults_dry_run_to_false() {
    let command = check(Caller::Ui, &["file.trash", "paths=/tmp/x"]).expect("valid");
    assert_eq!(command.get("dry-run"), Some(&Value::Bool(false)));
}

#[test]
fn group_open_takes_required_repeated_paths_for_every_caller() {
    let spec = COMMANDS
        .iter()
        .find(|spec| spec.name == "group.open")
        .expect("the reviewed group.open command");
    assert_eq!(spec.effect, Effect::View);
    assert!(!spec.undo);
    assert_eq!(spec.arguments.len(), 1);
    assert_eq!(spec.arguments[0].name, "paths");
    assert!(matches!(spec.arguments[0].kind, ArgKind::Paths));
    assert!(matches!(spec.arguments[0].presence, Presence::Required));

    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let command = check(caller, &["group.open", "paths=/tmp/a", "paths=/tmp/b"])
            .expect("every caller may name explicit folders");
        assert_eq!(
            command.get("paths"),
            Some(&Value::Paths(vec![
                PathBuf::from("/tmp/a"),
                PathBuf::from("/tmp/b")
            ]))
        );
        assert!(
            check(caller, &["group.open"]).is_err(),
            "{caller} must supply the paths"
        );
    }
}

#[test]
fn text_must_not_be_empty() {
    let command = check(Caller::Ui, &["group.rename", "name=Trips"]).expect("valid name");
    assert_eq!(command.get("name"), Some(&Value::Text("Trips".to_string())));

    let error = check(Caller::Ui, &["group.rename", "name="]).expect_err("empty is refused");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
    assert!(error.to_string().contains("not be empty"));
}

#[test]
fn choice_must_be_one_of_the_fixed_list() {
    let command =
        check(Caller::Ui, &["view.toggle-sidebar", "side=left"]).expect("left is allowed");
    assert_eq!(command.get("side"), Some(&Value::Choice("left")));

    let error =
        check(Caller::Ui, &["view.toggle-sidebar", "side=middle"]).expect_err("middle is not");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
    assert!(error.to_string().contains("left, right"));
}

#[test]
fn the_internal_drives_section_toggles_like_the_others() {
    let command = check(Caller::Ui, &["view.toggle-section", "section=internal"])
        .expect("internal is allowed");
    assert_eq!(command.get("section"), Some(&Value::Choice("internal")));

    let error = check(Caller::Ui, &["view.toggle-section", "section=pinboard"])
        .expect_err("pinboard is not a section");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
    assert!(
        error
            .to_string()
            .contains("recent, devices, internal, remote"),
        "the refusal names every choice: {error}"
    );
}

#[test]
fn the_sort_scope_defaults_to_folder() {
    let command =
        check(Caller::Ui, &["view.set-sort", "by=name", "order=ascending"]).expect("valid sort");
    assert_eq!(command.get("scope"), Some(&Value::Choice("folder")));

    let command = check(
        Caller::Ui,
        &[
            "view.set-sort",
            "by=name",
            "order=ascending",
            "scope=global",
        ],
    )
    .expect("valid sort");
    assert_eq!(command.get("scope"), Some(&Value::Choice("global")));
}

#[test]
fn clear_folder_sort_is_a_plain_settings_command_for_every_caller() {
    let sort =
        check(Caller::Ui, &["view.set-sort", "by=name", "order=ascending"]).expect("valid sort");
    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let clear = check(caller, &["view.clear-folder-sort"]).expect("clear-folder-sort is valid");
        assert_eq!(clear.effect(), Effect::Settings);
        assert_eq!(clear.effect(), sort.effect());
        assert!(clear.arguments().is_empty());
    }
}

#[test]
fn hidden_file_commands_follow_the_view_caller_rules() {
    // The same rule as `view.set-sort`: every caller may show or hide names,
    // because the change lists different names and touches no file.
    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        let set = check(caller, &["view.set-hidden", "enabled=true"]).expect("a bool is valid");
        assert_eq!(set.effect(), Effect::Settings);
        assert!(matches!(set.get("enabled"), Some(Value::Bool(true))));
        let toggle = check(caller, &["view.toggle-hidden"]).expect("the no-argument flip is valid");
        assert_eq!(toggle.effect(), Effect::Settings);
        assert!(toggle.arguments().is_empty());
    }

    let error = check(Caller::Ui, &["view.set-hidden"]).expect_err("enabled is required");
    assert!(matches!(error.kind(), CommandErrorKind::MissingArgument));
    let error = check(Caller::Ui, &["view.set-hidden", "enabled=maybe"]).expect_err("not a bool");
    assert!(matches!(error.kind(), CommandErrorKind::BadValue { .. }));
}

#[test]
fn number_values_are_hundredths_and_print_with_two_places() {
    assert_eq!(Number::from_hundredths(55).hundredths(), 55);
    assert_eq!(Number::from_hundredths(55).to_string(), "0.55");
    assert_eq!(format_hundredths(5), "0.05");
    assert_eq!(format_hundredths(100), "1.00");
    assert_eq!(format_hundredths(0), "0.00");
}

// -------------------------------------------------------------------------
// Errors
// -------------------------------------------------------------------------

#[test]
fn missing_required_argument_is_named() {
    let error = check(Caller::Ui, &["nav.go"]).expect_err("path is required");
    assert_eq!(error.command(), Some("nav.go"));
    assert_eq!(error.argument(), Some("path"));
    assert!(matches!(error.kind(), CommandErrorKind::MissingArgument));
    assert_eq!(
        error.to_string(),
        "command `nav.go`: argument `path`: missing"
    );
}

#[test]
fn unknown_argument_is_named() {
    let error = check(Caller::Ui, &["nav.go", "path=/tmp", "pth=/tmp"])
        .expect_err("pth is not an argument");
    assert_eq!(error.command(), Some("nav.go"));
    assert_eq!(error.argument(), Some("pth"));
    assert!(matches!(error.kind(), CommandErrorKind::UnknownArgument));
    assert_eq!(
        error.to_string(),
        "command `nav.go`: unknown argument `pth`"
    );
}

#[test]
fn a_single_valued_argument_may_not_repeat() {
    let error =
        check(Caller::Ui, &["nav.go", "path=/tmp", "path=/var"]).expect_err("path is single");
    assert_eq!(error.argument(), Some("path"));
    assert!(matches!(error.kind(), CommandErrorKind::DuplicateArgument));
    assert!(error.to_string().contains("given more than once"));
}

#[test]
fn unknown_command_suggests_the_closest_name() {
    let error = check(Caller::Ui, &["tab.clsoe"]).expect_err("typo");
    assert_eq!(error.command(), Some("tab.clsoe"));
    assert_eq!(error.argument(), None);
    assert_eq!(error.suggestion(), Some("tab.close"));
    assert!(matches!(
        error.kind(),
        CommandErrorKind::UnknownCommand {
            suggestion: Some("tab.close")
        }
    ));
    assert_eq!(
        error.to_string(),
        "unknown command `tab.clsoe`; did you mean `tab.close`?"
    );
}

#[test]
fn a_distant_typo_gets_no_suggestion() {
    let error = check(Caller::Ui, &["totally.bogus"]).expect_err("unknown");
    assert_eq!(error.suggestion(), None);
    assert_eq!(error.to_string(), "unknown command `totally.bogus`");
}

#[test]
fn a_known_command_is_not_an_unknown_command() {
    assert!(check(Caller::Ui, &["tab.close"]).is_ok());
}

// -------------------------------------------------------------------------
// key=value parsing
// -------------------------------------------------------------------------

#[test]
fn tokens_parse_into_a_command_and_arguments() {
    let invocation = parse_invocation(&["nav.go", "path=/home/kyle"]);
    assert_eq!(invocation.name(), "nav.go");
    assert_eq!(
        invocation.arguments(),
        &[("path".to_string(), "/home/kyle".into())]
    );
}

/// The window's commands work on any file name; everything that isn't a path
/// is text.
#[test]
fn a_path_argument_may_be_any_file_name() {
    use std::os::unix::ffi::OsStrExt;
    let odd = std::ffi::OsStr::from_bytes(b"/tmp/Caf\x82.txt");
    let check = |name: &str, key: &str| {
        let arguments = vec![(key.to_string(), odd.to_os_string())];
        Registry::new().validate(Caller::Ui, &Invocation::with_paths(name, arguments))
    };
    let trash = check("file.trash", "paths").unwrap();
    assert_eq!(trash.get("paths"), Some(&Value::Paths(vec![odd.into()])));
    let go = check("nav.go", "path").unwrap();
    assert_eq!(go.get("path"), Some(&Value::Path(odd.into())));
    let error = check("group.rename", "name").unwrap_err();
    assert!(error.to_string().contains("expected UTF-8 text"), "{error}");
}

#[test]
fn repeated_keys_are_kept_in_order() {
    let invocation = parse_invocation(&["file.copy", "paths=/tmp/a", "paths=/tmp/b", "to=/tmp/c"]);
    assert_eq!(invocation.arguments().len(), 3);
    assert_eq!(invocation.arguments()[0].1, "/tmp/a");
    assert_eq!(invocation.arguments()[1].1, "/tmp/b");
    assert_eq!(invocation.arguments()[2].1, "/tmp/c");
}

#[test]
fn a_value_may_contain_equals_and_spaces() {
    let invocation = parse_invocation(&["group.rename", "name=a=b c"]);
    assert_eq!(invocation.arguments()[0].0, "name");
    assert_eq!(invocation.arguments()[0].1, "a=b c");

    let command = check(Caller::Ui, &["group.rename", "name=a=b c"]).expect("valid text");
    assert_eq!(command.get("name"), Some(&Value::Text("a=b c".to_string())));
}

#[test]
fn a_token_without_equals_is_an_error() {
    let tokens = ["nav.go".to_string(), "path".to_string()];
    let error = Invocation::parse(&tokens).expect_err("no equals");
    assert!(matches!(
        error.kind(),
        CommandErrorKind::MalformedToken { .. }
    ));
    assert!(error.to_string().contains("expected key=value"));
}

#[test]
fn an_empty_argument_name_is_an_error() {
    let tokens = ["nav.go".to_string(), "=/tmp".to_string()];
    let error = Invocation::parse(&tokens).expect_err("empty key");
    assert!(matches!(
        error.kind(),
        CommandErrorKind::EmptyArgumentName { .. }
    ));
}

#[test]
fn no_tokens_is_a_missing_command() {
    let error = Invocation::parse(&[]).expect_err("no command");
    assert!(matches!(error.kind(), CommandErrorKind::MissingCommand));
    assert_eq!(error.to_string(), "missing command name");
}

// -------------------------------------------------------------------------
// The caller rules
// -------------------------------------------------------------------------

#[test]
fn ui_and_hotkey_may_fill_files_paths_from_context() {
    for caller in [Caller::Ui, Caller::Hotkey] {
        let command = check(caller, &["file.trash"]).expect("context is allowed");
        assert!(command.get("paths").is_none());
        assert_eq!(command.get("dry-run"), Some(&Value::Bool(false)));
    }
}

#[test]
fn cli_and_agent_may_not_fill_files_paths_from_context() {
    for caller in [Caller::Cli, Caller::Agent] {
        let error = check(caller, &["file.trash"]).expect_err("no context for this caller");
        assert_eq!(error.command(), Some("file.trash"));
        assert_eq!(error.argument(), Some("paths"));
        assert!(matches!(
            error.kind(),
            CommandErrorKind::ForbiddenFromContext { caller: actual } if *actual == caller
        ));
        let text = error.to_string();
        assert!(text.contains(caller.as_str()));
        assert!(text.contains("may not fill a Files path from context"));
    }
}

#[test]
fn new_file_is_a_menu_only_files_command_with_name_and_current_folder() {
    let spec = Registry::new()
        .command("file.new-file")
        .expect("the reviewed command exists");
    assert_eq!(spec.effect, Effect::Files);
    assert!(
        !spec.undo,
        "creation leaves the previous undo entry available"
    );
    assert_eq!(spec.arguments().len(), 3, "name, in and the added dry-run");
    let name = spec.argument("name").expect("a required name");
    assert_eq!(name.kind, ArgKind::Text);
    assert_eq!(name.presence, Presence::Required);
    let folder = spec.argument("in").expect("the folder");
    assert_eq!(folder.kind, ArgKind::Path);
    assert_eq!(
        folder.presence,
        Presence::Context(ContextSource::CurrentFolder)
    );

    assert!(UI_ONLY_MENU_COMMANDS.contains(&"file.new-file"));
    assert!(caller_allowed("file.new-file", Effect::Files, Caller::Ui));
    for caller in [Caller::Hotkey, Caller::Cli, Caller::Agent] {
        assert!(!caller_allowed("file.new-file", Effect::Files, caller));
        let error = check(caller, &["file.new-file", "name=a.txt", "in=/tmp"])
            .expect_err("only the background menu may create a file");
        assert!(matches!(
            error.kind(),
            CommandErrorKind::ForbiddenCaller { caller: actual } if *actual == caller
        ));
    }

    assert!(check(Caller::Ui, &["file.new-file", "name=a.txt", "in=/tmp"]).is_ok());
    assert!(check(Caller::Ui, &["file.new-file", "name=a.txt"]).is_ok());
    assert!(check(Caller::Ui, &["file.new-file", "in=/tmp"]).is_err());
    assert!(check(Caller::Ui, &["file.new-file", "name=", "in=/tmp"]).is_err());
}

#[test]
fn cli_and_agent_must_give_every_files_context_path() {
    for caller in [Caller::Cli, Caller::Agent] {
        assert!(check(caller, &["file.copy", "to=/tmp/c"]).is_err());
        assert!(check(caller, &["file.move", "to=/tmp/c"]).is_err());
        assert!(check(caller, &["file.new-folder", "name=New"]).is_err());
        assert!(check(caller, &["file.rename", "name=New"]).is_err());
    }
}

#[test]
fn every_caller_may_give_explicit_files_paths() {
    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        assert!(check(caller, &["file.copy", "paths=/tmp/a", "to=/tmp/c"]).is_ok());
        assert!(check(caller, &["file.trash", "paths=/tmp/x"]).is_ok());
        assert!(check(caller, &["file.new-folder", "name=New", "in=/tmp"],).is_ok());
    }
}

#[test]
fn the_context_rule_applies_only_to_files_commands() {
    for caller in [Caller::Cli, Caller::Agent] {
        assert!(check(caller, &["app.disk-usage"]).is_ok());
        assert!(check(caller, &["pins.add"]).is_ok());
    }
}

#[test]
fn context_rules_are_pure_functions_over_every_caller() {
    let registry = Registry::new();
    let trash = registry.command("file.trash").expect("catalogue");
    let paths = trash.argument("paths").expect("paths");

    assert!(may_use_context(Caller::Ui, trash.effect, paths));
    assert!(may_use_context(Caller::Hotkey, trash.effect, paths));
    assert!(!may_use_context(Caller::Cli, trash.effect, paths));
    assert!(!may_use_context(Caller::Agent, trash.effect, paths));

    assert!(!must_supply(Caller::Ui, trash.effect, paths));
    assert!(!must_supply(Caller::Hotkey, trash.effect, paths));
    assert!(must_supply(Caller::Cli, trash.effect, paths));
    assert!(must_supply(Caller::Agent, trash.effect, paths));

    let disk_usage = registry.command("app.disk-usage").expect("catalogue");
    let path = disk_usage.argument("path").expect("path");
    assert!(may_use_context(Caller::Cli, disk_usage.effect, path));
    assert!(may_use_context(Caller::Agent, disk_usage.effect, path));
    assert!(!must_supply(Caller::Cli, disk_usage.effect, path));
    assert!(!may_use_context(
        Caller::Cli,
        disk_usage.effect,
        &DRY_RUN_ARG
    ));

    let nav = registry.command("nav.go").expect("catalogue");
    let required = nav.argument("path").expect("path");
    for caller in [Caller::Ui, Caller::Hotkey, Caller::Cli, Caller::Agent] {
        assert!(must_supply(caller, nav.effect, required));
    }
}

// -------------------------------------------------------------------------
// The dispatcher
// -------------------------------------------------------------------------

struct Recorder {
    seen: Vec<CheckedCommand>,
    outcome: Outcome,
}

impl Recorder {
    fn new(outcome: Outcome) -> Self {
        Self {
            seen: Vec::new(),
            outcome,
        }
    }
}

impl Handler for Recorder {
    fn handle(&mut self, command: &CheckedCommand) -> Outcome {
        self.seen.push(command.clone());
        self.outcome.clone()
    }
}

#[test]
fn a_valid_call_reaches_the_handler_once() {
    let mut handler = Recorder::new(Outcome::Done);
    let outcome = Registry::new().dispatch(
        Caller::Ui,
        &parse_invocation(&["nav.go", "path=/tmp"]),
        &mut handler,
    );

    assert_eq!(outcome, Outcome::Done);
    assert_eq!(handler.seen.len(), 1);
    assert_eq!(handler.seen[0].name(), "nav.go");
    assert_eq!(handler.seen[0].effect(), Effect::View);
}

#[test]
fn an_invalid_call_never_reaches_the_handler() {
    let mut handler = Recorder::new(Outcome::Done);
    let outcome =
        Registry::new().dispatch(Caller::Ui, &parse_invocation(&["nav.go"]), &mut handler);

    assert!(matches!(outcome, Outcome::Error(_)));
    assert!(handler.seen.is_empty());
}

#[test]
fn a_forbidden_call_never_reaches_the_handler() {
    let mut handler = Recorder::new(Outcome::Done);
    let outcome = Registry::new().dispatch(
        Caller::Cli,
        &parse_invocation(&["file.trash"]),
        &mut handler,
    );

    assert!(matches!(outcome, Outcome::Error(_)));
    assert!(handler.seen.is_empty());
}

#[test]
fn the_handler_outcome_is_returned_unchanged() {
    let plan = vec!["trash /tmp/x".to_string()];
    let mut handler = Recorder::new(Outcome::DryRun(plan.clone()));
    let outcome = Registry::new().dispatch(
        Caller::Cli,
        &parse_invocation(&["file.trash", "paths=/tmp/x", "dry-run=true"]),
        &mut handler,
    );

    assert_eq!(outcome, Outcome::DryRun(plan));
    assert_eq!(handler.seen.len(), 1);
    assert!(handler.seen[0].dry_run());
}

// -------------------------------------------------------------------------
// Printing
// -------------------------------------------------------------------------

#[test]
fn a_checked_command_prints_in_catalogue_order() {
    let command = check(
        Caller::Ui,
        &[
            "view.set-sort",
            "scope=global",
            "order=descending",
            "by=size",
        ],
    )
    .expect("valid sort");
    assert_eq!(
        command.to_string(),
        "view.set-sort by=size order=descending scope=global"
    );
}

#[test]
fn paths_print_once_per_key() {
    let command =
        check(Caller::Ui, &["file.copy", "paths=/a", "paths=/b", "to=/c"]).expect("valid copy");
    assert_eq!(
        command.to_string(),
        "file.copy paths=/a paths=/b to=/c dry-run=false"
    );
}

#[test]
fn usage_lists_arguments_in_catalogue_order() {
    let registry = Registry::new();

    let sort = registry.command("view.set-sort").expect("catalogue");
    assert_eq!(
        sort.usage(),
        "view.set-sort by (name|modified|size|type|created) order (ascending|descending) scope? (folder|global; default folder)"
    );

    let trash = registry.command("file.trash").expect("catalogue");
    assert_eq!(
        trash.usage(),
        "file.trash paths? (paths, from selection) dry-run? (bool; default false)"
    );

    let quit = registry.command("app.quit").expect("catalogue");
    assert_eq!(quit.usage(), "app.quit");
}

#[test]
fn the_blocked_job_administrator_commands_are_ui_only_and_unbindable() {
    for name in [
        "file.delete-as-admin",
        "file.take-ownership",
        "file.copy-as-admin",
    ] {
        let spec = Registry::new().command(name).expect("the reviewed command");
        assert_eq!(spec.effect, Effect::System);
        assert!(!spec.undo);
        assert!(caller_allowed(name, Effect::System, Caller::Ui));
        for caller in [Caller::Agent, Caller::Cli, Caller::Hotkey] {
            assert!(
                !caller_allowed(name, Effect::System, caller),
                "{name} {caller:?}"
            );
        }
        assert!(!is_bindable(name), "{name}");
        // Paths are required: never the selection by default.
        assert!(check(Caller::Ui, &[name]).is_err(), "{name}");
    }
    assert!(check(Caller::Ui, &["file.delete-as-admin", "paths=/mnt/a"]).is_ok());
    assert!(check(Caller::Agent, &["file.delete-as-admin", "paths=/mnt/a"]).is_err());
    assert!(
        check(
            Caller::Ui,
            &[
                "file.take-ownership",
                "paths=/mnt/a",
                "then=move",
                "to=/home/k"
            ]
        )
        .is_ok()
    );
    assert!(check(Caller::Ui, &["file.copy-as-admin", "paths=/mnt/a"]).is_err());
    assert!(
        check(
            Caller::Ui,
            &["file.copy-as-admin", "paths=/mnt/a", "to=/home/k"]
        )
        .is_ok()
    );
}
