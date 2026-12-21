//! GPUI projection of the framework-free command catalogue.

use gpui::Action;
use gpui_kit::{App, KeyBinding, Menu, MenuItem};
use snail_ui::commands::{
    Command, CommandContext, CommandId, InputGuard, MenuGroup, ShortcutPlatform, aliases, commands,
    context_predicate, display_binding,
};

/// Every shortcut, native menu item and palette command dispatches this one action type.
#[derive(Action, Clone, Copy, Debug, PartialEq, Eq)]
#[action(namespace = snail, no_json)]
pub struct RunCommand(pub CommandId);

fn native_binding(catalogue_binding: &str) -> String {
    // The catalogue's "cmd" is the primary shortcut modifier, displayed as Ctrl off Mac.
    // GPUI's literal "cmd" means the Super key everywhere, so ask for its portable modifier.
    catalogue_binding.replace("cmd-", "secondary-")
}

fn binding_predicates(command: &Command) -> Vec<String> {
    let mut predicates = vec![context_predicate(command)];
    if matches!(
        command.id,
        CommandId::ViewSource | CommandId::PrintMail | CommandId::SaveEml
    ) {
        predicates.push("List && !Input".to_string());
    }
    if command.input == InputGuard::Allow {
        predicates.push(format!("{} && Input", command.context.key_context()));
        // A Global command is available inside every nested region. When an Input owns the
        // focused path, project the same action at that nearer context as well so its built-in
        // Escape/arrows/Enter bindings cannot shadow an explicitly input-safe app command.
        if command.context == CommandContext::Global {
            predicates.extend(
                [
                    CommandContext::List,
                    CommandContext::Reading,
                    CommandContext::Compose,
                    CommandContext::Calendar,
                    CommandContext::Search,
                    CommandContext::Editor,
                    CommandContext::Feeds,
                ]
                .map(|context| format!("{} && Input", context.key_context())),
            );
        }
    }
    predicates
}

pub fn key_bindings() -> Vec<KeyBinding> {
    let mut bindings = Vec::new();
    for command in commands() {
        for predicate in binding_predicates(command) {
            for binding in std::iter::once(command.default_binding).chain(aliases(command.id)) {
                if binding.is_empty() {
                    continue;
                }
                bindings.push(KeyBinding::new(
                    &native_binding(binding),
                    RunCommand(command.id),
                    Some(&predicate),
                ));
            }
        }
    }
    bindings
}

pub fn binding_label(command: &Command, platform: ShortcutPlatform, cx: &App) -> String {
    if command.id == CommandId::QuickAddReminder {
        display_binding(crate::settings::quick_add_shortcut(cx).binding(), platform)
    } else {
        snail_ui::commands::bindings_label(command, platform)
    }
}

pub fn rebind_quick_add(cx: &mut App) {
    let mut bindings: Vec<_> = cx
        .key_bindings()
        .borrow()
        .bindings()
        .filter(|binding| {
            !matches!(
                binding.action().as_any().downcast_ref::<RunCommand>(),
                Some(RunCommand(CommandId::QuickAddReminder))
            )
        })
        .cloned()
        .collect();
    let command = snail_ui::commands::command(CommandId::QuickAddReminder);
    let chord = crate::settings::quick_add_shortcut(cx).binding();
    bindings.extend(binding_predicates(command).into_iter().map(|predicate| {
        KeyBinding::new(
            &native_binding(chord),
            RunCommand(command.id),
            Some(&predicate),
        )
    }));
    cx.clear_key_bindings();
    cx.bind_keys(bindings);
    #[cfg(target_os = "macos")]
    cx.set_menus(native_menus());
}

pub fn native_menus() -> Vec<Menu> {
    const GROUPS: [MenuGroup; 6] = [
        MenuGroup::Application,
        MenuGroup::File,
        MenuGroup::Edit,
        MenuGroup::Message,
        MenuGroup::Calendar,
        MenuGroup::View,
    ];
    GROUPS
        .into_iter()
        .filter_map(|group| {
            let mut entries: Vec<_> = commands()
                .iter()
                .filter_map(|command| {
                    command
                        .menu
                        .filter(|placement| placement.group == group)
                        .map(|placement| (placement.order, command))
                })
                .collect();
            entries.sort_by_key(|(order, _)| *order);
            (!entries.is_empty()).then(|| {
                Menu::new(group.title()).items(
                    entries.into_iter().map(|(_, command)| {
                        MenuItem::action(command.title, RunCommand(command.id))
                    }),
                )
            })
        })
        .collect()
}

pub fn install(cx: &mut App) {
    cx.bind_keys(key_bindings());
    if crate::settings::quick_add_shortcut(cx) != crate::settings::QuickAddShortcut::default() {
        rebind_quick_add(cx);
    }
    #[cfg(target_os = "macos")]
    cx.set_menus(native_menus());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_add_keys_match_calendar_and_other_workspaces_without_stealing_typed_q() {
        use gpui_kit::{KeyContext, Keymap, Keystroke};

        let map = Keymap::new(key_bindings());
        let matched = |map: &Keymap, chord: &str, contexts: &[&str], id: CommandId| {
            let stack: Vec<_> = contexts
                .iter()
                .map(|text| KeyContext::parse(text).unwrap())
                .collect();
            let key = Keystroke::parse(chord).unwrap();
            map.bindings_for_input(&[key], &stack)
                .0
                .iter()
                .any(|binding| {
                    binding.action().as_any().downcast_ref::<RunCommand>() == Some(&RunCommand(id))
                })
        };
        assert!(matched(
            &map,
            "q",
            &["Global Calendar", "Calendar", "Reminders"],
            CommandId::CalendarQuickAdd
        ));
        assert!(!matched(
            &map,
            "q",
            &["Global Calendar", "Calendar", "Input"],
            CommandId::CalendarQuickAdd
        ));
        let command = snail_ui::commands::command(CommandId::QuickAddReminder);
        for choice in crate::settings::QuickAddShortcut::ALL {
            let chord = native_binding(choice.binding());
            let bindings = binding_predicates(command)
                .into_iter()
                .map(|predicate| KeyBinding::new(&chord, RunCommand(command.id), Some(&predicate)))
                .collect();
            let map = Keymap::new(bindings);
            for workspace in [
                "Global Calendar",
                "Global List Reading",
                "Global Feeds",
                "Global",
            ] {
                assert!(matched(&map, &chord, &[workspace], command.id));
            }
        }
    }

    #[test]
    fn every_catalogue_binding_constructs_in_gpui() {
        let bindings = key_bindings();
        assert_eq!(
            bindings.len(),
            commands()
                .iter()
                .map(|command| binding_predicates(command).len()
                    * (usize::from(!command.default_binding.is_empty())
                        + aliases(command.id).count()))
                .sum::<usize>()
        );
        assert!(
            bindings
                .iter()
                .all(|binding| !binding.keystrokes().is_empty())
        );
        let action_name = bindings[0].action().name();
        assert!(
            bindings
                .iter()
                .all(|binding| binding.action().name() == action_name)
        );
    }

    #[test]
    fn global_input_safe_commands_project_into_nested_input_contexts() {
        let cancel = commands()
            .iter()
            .find(|command| command.id == CommandId::Cancel)
            .unwrap();
        let predicates = binding_predicates(cancel);
        assert!(predicates.iter().any(|value| value == "Search && Input"));
        assert!(predicates.iter().any(|value| value == "Compose && Input"));
        assert!(predicates.iter().any(|value| value == "Editor && Input"));
    }

    #[test]
    fn every_menu_placement_projects_to_a_native_item() {
        let expected = commands()
            .iter()
            .filter(|command| command.menu.is_some())
            .count();
        let actual = native_menus()
            .iter()
            .map(|menu| menu.items.len())
            .sum::<usize>();
        assert_eq!(actual, expected);
    }
}
