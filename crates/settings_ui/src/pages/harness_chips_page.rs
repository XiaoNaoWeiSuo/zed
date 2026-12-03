use agent::HarnessChip;
use editor::Editor;
use gpui::{App, Context, Entity, ReadGlobal as _, ScrollHandle, SharedString, Window, prelude::*};
use settings::{HarnessChipContent, SettingsStore, update_settings_file};
use ui::{Divider, Switch, ToggleState, Tooltip, prelude::*};
use util::ResultExt as _;

use crate::SettingsWindow;

pub(crate) fn render_harness_chips_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let hidden = hidden_builtin_ids(cx);
    let custom_chips = custom_chips(cx);
    let builtins = HarnessChip::builtins();

    v_flex()
        .id("harness-chips-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .gap_2()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(
            h_flex()
                .w_full()
                .justify_between()
                .child(
                    v_flex().child(Label::new("Harness Chips")).child(
                        Label::new("Choose the instructions used to guide agent conversations.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .child(add_button(settings_window, window, cx)),
        )
        .child(Divider::horizontal())
        .child(
            Label::new("Built-in Chips")
                .size(LabelSize::Small)
                .color(Color::Muted),
        )
        .children(builtins.into_iter().enumerate().flat_map(|(index, chip)| {
            let hidden = hidden.iter().any(|hidden_id| hidden_id == &chip.id);
            let mut rows = vec![render_builtin_row(chip, hidden)];
            if index + 1 < HarnessChip::builtins().len() {
                rows.push(Divider::horizontal().into_any_element());
            }
            rows
        }))
        .child(
            Label::new("Custom Chips")
                .size(LabelSize::Small)
                .color(Color::Muted)
                .mt_2(),
        )
        .when(custom_chips.is_empty(), |this| {
            this.child(
                Label::new("No custom chips added yet.")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
        })
        .children({
            let custom_chip_count = custom_chips.len();
            custom_chips
                .into_iter()
                .enumerate()
                .flat_map(move |(index, chip)| {
                    let mut rows = vec![render_custom_row(chip, settings_window, window, cx)];
                    if index + 1 < custom_chip_count {
                        rows.push(Divider::horizontal().into_any_element());
                    }
                    rows
                })
        })
        .into_any_element()
}

fn hidden_builtin_ids(cx: &App) -> Vec<String> {
    SettingsStore::global(cx)
        .raw_user_settings()
        .and_then(|settings| settings.content.agent.as_ref())
        .and_then(|agent| agent.disabled_harness_chips.clone())
        .unwrap_or_default()
}

fn custom_chips(cx: &App) -> Vec<HarnessChip> {
    SettingsStore::global(cx)
        .raw_user_settings()
        .and_then(|settings| settings.content.agent.as_ref())
        .and_then(|agent| agent.harness_chips.clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|chip| HarnessChip::valid(&chip.id, &chip.name, &chip.instructions))
        .map(|chip| HarnessChip {
            id: chip.id,
            name: chip.name,
            instructions: chip.instructions,
        })
        .collect()
}

fn add_button(
    _settings_window: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> impl IntoElement {
    let settings_window = cx.entity().downgrade();
    Button::new("add-harness-chip", "Add Chip")
        .style(ButtonStyle::Outlined)
        .start_icon(
            Icon::new(IconName::Plus)
                .size(IconSize::Small)
                .color(Color::Muted),
        )
        .on_click(move |_event, window, cx| {
            settings_window
                .update(cx, |this, cx| {
                    open_harness_chip_form(this, None, window, cx)
                })
                .log_err();
        })
}

fn render_builtin_row(chip: HarnessChip, hidden: bool) -> AnyElement {
    let id = chip.id.clone();
    let can_hide = id != HarnessChip::DEFAULT_ID;
    h_flex()
        .w_full()
        .justify_between()
        .py_2()
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .child(Label::new(chip.name))
                .child(
                    Label::new(chip.instructions)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(2),
                ),
        )
        .child(
            Switch::new(
                SharedString::from(format!("harness-chip-toggle-{id}")),
                if hidden {
                    ToggleState::Unselected
                } else {
                    ToggleState::Selected
                },
            )
            .disabled(!can_hide)
            .tab_index(0_isize)
            .on_click(move |state, _window, cx| {
                let enabled = matches!(state, ToggleState::Selected);
                let id = id.clone();
                update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
                    let disabled = settings
                        .agent
                        .get_or_insert_default()
                        .disabled_harness_chips
                        .get_or_insert_default();
                    if enabled {
                        disabled.retain(|disabled_id| disabled_id != &id);
                    } else if !disabled.contains(&id) {
                        disabled.push(id);
                    }
                });
            }),
        )
        .into_any_element()
}

fn render_custom_row(
    chip: HarnessChip,
    _settings_window: &SettingsWindow,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let id = chip.id.clone();
    let edit_chip = chip.clone();
    let settings_window_handle = cx.entity().downgrade();
    h_flex()
        .w_full()
        .justify_between()
        .py_2()
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .child(Label::new(chip.name))
                .child(
                    Label::new(chip.instructions)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .line_clamp(2),
                ),
        )
        .child(
            h_flex()
                .gap_1()
                .child(
                    IconButton::new(format!("edit-harness-chip-{id}"), IconName::Settings)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("Edit Chip"))
                        .on_click(move |_event, window, cx| {
                            settings_window_handle
                                .update(cx, |this, cx| {
                                    open_harness_chip_form(
                                        this,
                                        Some(edit_chip.clone()),
                                        window,
                                        cx,
                                    )
                                })
                                .log_err();
                        }),
                )
                .child(
                    IconButton::new(format!("delete-harness-chip-{id}"), IconName::Trash)
                        .icon_size(IconSize::Small)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("Remove Chip"))
                        .on_click(move |_event, _window, cx| {
                            let id = id.clone();
                            update_settings_file(
                                <dyn fs::Fs>::global(cx),
                                cx,
                                move |settings, _| {
                                    if let Some(chips) = settings
                                        .agent
                                        .as_mut()
                                        .and_then(|agent| agent.harness_chips.as_mut())
                                    {
                                        chips.retain(|chip| chip.id != id);
                                    }
                                },
                            );
                        }),
                ),
        )
        .into_any_element()
}

pub(crate) struct HarnessChipForm {
    original_id: Option<String>,
    id: Entity<Editor>,
    name: Entity<Editor>,
    instructions: Entity<Editor>,
    error: Option<SharedString>,
}

impl HarnessChipForm {
    fn new(
        existing: Option<HarnessChip>,
        window: &mut Window,
        cx: &mut Context<SettingsWindow>,
    ) -> Self {
        let original_id = existing.as_ref().map(|chip| chip.id.clone());
        let id = existing.as_ref().map(|chip| chip.id.as_str());
        let name = existing.as_ref().map(|chip| chip.name.as_str());
        let instructions = existing.as_ref().map(|chip| chip.instructions.as_str());
        Self {
            original_id,
            id: new_input("lowercase-id", id, window, cx),
            name: new_input("Chip name", name, window, cx),
            instructions: new_multiline_input("Instructions", instructions, window, cx),
            error: None,
        }
    }
}

fn new_input(
    placeholder: &str,
    initial: Option<&str>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::single_line(window, cx);
        editor.set_placeholder_text(placeholder, window, cx);
        if let Some(initial) = initial {
            editor.set_text(initial, window, cx);
        }
        editor
    })
}

fn new_multiline_input(
    placeholder: &str,
    initial: Option<&str>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> Entity<Editor> {
    cx.new(|cx| {
        let mut editor = Editor::auto_height(3, 12, window, cx);
        editor.set_placeholder_text(placeholder, window, cx);
        editor.set_soft_wrap_mode(language::language_settings::SoftWrap::EditorWidth, cx);
        editor.set_show_gutter(false, cx);
        editor.set_show_wrap_guides(false, cx);
        editor.set_show_indent_guides(false, cx);
        if let Some(initial) = initial {
            editor.set_text(initial, window, cx);
        }
        editor
    })
}

fn open_harness_chip_form(
    settings_window: &mut SettingsWindow,
    existing: Option<HarnessChip>,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let title = if existing.is_some() {
        "Edit Harness Chip"
    } else {
        "Add Harness Chip"
    };
    settings_window.harness_chip_form = Some(HarnessChipForm::new(existing, window, cx));
    settings_window.push_dynamic_sub_page(
        title,
        "Agent Configuration",
        Some("agent.harness_chips"),
        true,
        render_harness_chip_form_page,
        window,
        cx,
    );
}

fn render_harness_chip_form_page(
    settings_window: &SettingsWindow,
    scroll_handle: &ScrollHandle,
    _window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let Some(form) = settings_window.harness_chip_form.as_ref() else {
        return div().into_any_element();
    };
    v_flex()
        .id("harness-chip-form-page")
        .size_full()
        .pt_2p5()
        .px_8()
        .pb_16()
        .gap_4()
        .track_scroll(scroll_handle)
        .overflow_y_scroll()
        .child(render_form_field(
            settings_window,
            "ID",
            "Lowercase letters, numbers, and hyphens. IDs cannot match a built-in chip.",
            &form.id,
            false,
            cx,
        ))
        .child(render_form_field(
            settings_window,
            "Name",
            "The name shown in the chip selector.",
            &form.name,
            false,
            cx,
        ))
        .child(render_form_field(
            settings_window,
            "Instructions",
            "These instructions guide the agent's execution style while preserving its full capabilities and permissions.",
            &form.instructions,
            true,
            cx,
        ))
        .when_some(form.error.clone(), |this, error| {
            this.child(Label::new(error).size(LabelSize::Small).color(Color::Error))
        })
        .child(
            h_flex()
                .w_full()
                .justify_end()
                .gap_2()
                .child(
                    Button::new("harness-chip-cancel", "Cancel")
                        .style(ButtonStyle::Subtle)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.harness_chip_form = None;
                            this.pop_sub_page(window, cx);
                        })),
                )
                .child(
                    Button::new("harness-chip-save", "Save")
                        .style(ButtonStyle::Filled)
                        .on_click(cx.listener(|this, _, window, cx| {
                            save_harness_chip_form(this, window, cx)
                        })),
                ),
        )
        .into_any_element()
}

fn render_form_field(
    settings_window: &SettingsWindow,
    title: &'static str,
    description: &'static str,
    editor: &Entity<Editor>,
    multiline: bool,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let control = v_flex()
        .w_full()
        .min_w_64()
        .when(multiline, |this| {
            this.min_h(rems(5.)).max_h(rems(18.)).py_2()
        })
        .when(!multiline, |this| this.h_8().px_2())
        .rounded_md()
        .border_1()
        .border_color(cx.theme().colors().border)
        .bg(cx.theme().colors().editor_background)
        .child(editor.clone());
    if multiline {
        v_flex()
            .w_full()
            .gap_1()
            .child(Label::new(title))
            .child(
                Label::new(description)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .child(control)
            .into_any_element()
    } else {
        crate::render_settings_item_layout(
            settings_window,
            title,
            description,
            control.into_any_element(),
            None,
            None,
            None,
            false,
            cx,
        )
        .into_any_element()
    }
}

fn save_harness_chip_form(
    settings_window: &mut SettingsWindow,
    window: &mut Window,
    cx: &mut Context<SettingsWindow>,
) {
    let Some(form) = settings_window.harness_chip_form.as_ref() else {
        return;
    };
    let original_id = form.original_id.clone();
    let id = form.id.read(cx).text(cx).trim().to_string();
    let name = form.name.read(cx).text(cx).trim().to_string();
    let instructions = form.instructions.read(cx).text(cx).trim().to_string();
    if !HarnessChip::valid(&id, &name, &instructions) {
        if let Some(form) = settings_window.harness_chip_form.as_mut() {
            form.error = Some("Use a valid unique ID, name, and non-empty instructions. IDs use lowercase letters, numbers, and hyphens.".into());
        }
        cx.notify();
        return;
    }
    if HarnessChip::builtins().iter().any(|chip| chip.id == id)
        || custom_chips(cx)
            .iter()
            .any(|chip| chip.id == id && Some(chip.id.clone()) != original_id)
    {
        if let Some(form) = settings_window.harness_chip_form.as_mut() {
            form.error = Some(format!("A harness chip with ID \"{id}\" already exists.").into());
        }
        cx.notify();
        return;
    }
    update_settings_file(<dyn fs::Fs>::global(cx), cx, move |settings, _| {
        let chips = settings
            .agent
            .get_or_insert_default()
            .harness_chips
            .get_or_insert_default();
        if let Some(original_id) = original_id {
            if let Some(chip) = chips.iter_mut().find(|chip| chip.id == original_id) {
                *chip = HarnessChipContent {
                    id: id.clone(),
                    name: name.clone(),
                    instructions: instructions.clone(),
                };
                return;
            }
        }
        chips.push(HarnessChipContent {
            id,
            name,
            instructions,
        });
    });
    settings_window.harness_chip_form = None;
    settings_window.pop_sub_page(window, cx);
}
