use freya::prelude::*;
use freya_components::input::InputValidator;

use crate::{
    icons::CHEVRON_DOWN,
    labels::{CustomLabel, LabelCondition, LabelField, LabelOperator},
    state::AppState,
    theme::{ACCOUNT_COLORS, DARK},
    widgets::{divider, icon},
};

const MATCH_OPTIONS: &[&str] = &["Match all", "Match any"];
const FIELD_OPTIONS: &[&str] = &["From", "To", "Subject"];
const OPERATOR_OPTIONS: &[&str] = &["contains", "doesn't contain", "equals"];

#[derive(PartialEq)]
pub struct LabelsView {
    pub state: AppState,
}

impl Component for LabelsView {
    fn render(&self) -> impl IntoElement {
        let state = self.state;
        let labels = state.settings.read().custom_labels.clone();
        let mut editors = rect().width(Size::fill()).vertical().spacing(12.);
        if labels.is_empty() {
            editors = editors.child(
                label()
                    .text(
                        "No custom labels yet. Use + next to Labels in the sidebar to create one.",
                    )
                    .color(DARK.muted),
            );
        } else {
            for custom_label in labels {
                editors = editors.child(rect().key(custom_label.id).child(CustomLabelEditor {
                    state,
                    custom_label,
                }));
            }
        }

        rect()
            .width(Size::fill())
            .height(Size::fill())
            .spacing(16.)
            .child(
                rect()
                    .spacing(4.)
                    .child(
                        label()
                            .text("Custom labels")
                            .font_size(24.)
                            .font_weight(FontWeight::BOLD)
                            .color(DARK.text),
                    )
                    .child(
                        label()
                            .text("Automatically tag messages that match your conditions.")
                            .color(DARK.muted),
                    ),
            )
            .child(divider())
            .child(ScrollView::new().height(Size::fill()).child(editors))
    }
}

#[derive(Clone, PartialEq)]
struct ConditionDraft {
    id: usize,
    condition: LabelCondition,
}

#[derive(PartialEq)]
struct CustomLabelEditor {
    state: AppState,
    custom_label: CustomLabel,
}

impl Component for CustomLabelEditor {
    fn render(&self) -> impl IntoElement {
        let name = use_state(|| self.custom_label.name.clone());
        let color = use_state(|| self.custom_label.color);
        let match_any = use_state(|| self.custom_label.match_any);
        let conditions = use_state(|| {
            self.custom_label
                .conditions
                .iter()
                .cloned()
                .enumerate()
                .map(|(id, condition)| ConditionDraft { id, condition })
                .collect::<Vec<_>>()
        });
        let next_condition_id = use_state(|| self.custom_label.conditions.len());
        let label_id = self.custom_label.id;

        let mut save_state = self.state;
        let save_name = name.clone();
        let save_color = color.clone();
        let save_match_any = match_any.clone();
        let save_conditions = conditions.clone();
        let save = rect()
            .padding((7., 12., 7., 12.))
            .corner_radius(6.)
            .background(DARK.accent)
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| {
                let saved_conditions = save_conditions
                    .read()
                    .iter()
                    .map(|draft| draft.condition.clone())
                    .collect::<Vec<_>>();
                save_state.update_settings(|settings| {
                    if let Some(label) = settings
                        .custom_labels
                        .iter_mut()
                        .find(|label| label.id == label_id)
                    {
                        label.name = save_name.read().trim().to_string();
                        label.color = *save_color.read();
                        label.match_any = *save_match_any.read();
                        label.conditions = saved_conditions;
                    }
                });
            }))
            .child(label().text("Save label").color(DARK.accent_text));

        let mut delete_state = self.state;
        let delete = rect()
            .padding((7., 12., 7., 12.))
            .corner_radius(6.)
            .background(DARK.panel)
            .border(Border::new().fill(DARK.divider).width(1.))
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| {
                delete_state.update_settings(|settings| {
                    settings.custom_labels.retain(|label| label.id != label_id);
                });
            }))
            .child(label().text("Delete").color(DARK.text));

        let mut mode_selection = match_any.clone();
        let mode_picker = DropdownSelect {
            selected: if match_any() { 1 } else { 0 },
            options: MATCH_OPTIONS,
            on_select: EventHandler::new(move |index: usize| {
                mode_selection.set(index == 1);
            }),
        };

        let label_colors = ACCOUNT_COLORS
            .iter()
            .copied()
            .chain(std::iter::once((128, 128, 128)))
            .collect::<Vec<_>>();
        let mut color_rows = rect().vertical().spacing(5.);
        for color_row in label_colors.chunks(6) {
            let mut dots = rect().horizontal().spacing(6.);
            for &candidate in color_row {
                let selected = color() == candidate;
                let mut set_color = color.clone();
                dots = dots.child(
                    rect()
                        .width(Size::px(19.))
                        .height(Size::px(19.))
                        .padding(1.)
                        .corner_radius(10.)
                        .background(Color::from(DARK.bg))
                        .border(
                            Border::new()
                                .fill(if selected { DARK.text } else { DARK.divider })
                                .width(if selected { 2. } else { 1. }),
                        )
                        .cursor(CursorIcon::Pointer)
                        .on_press(EventHandler::new(move |_| set_color.set(candidate)))
                        .child(
                            rect()
                                .width(Size::fill())
                                .height(Size::fill())
                                .corner_radius(8.)
                                .background(Color::from(candidate)),
                        ),
                );
            }
            color_rows = color_rows.child(dots);
        }

        let mut condition_rows = rect().width(Size::fill()).vertical().spacing(7.);
        for (index, draft) in conditions.read().iter().cloned().enumerate() {
            let connector = if index == 0 {
                "IF"
            } else if match_any() {
                "OR"
            } else {
                "AND"
            };
            condition_rows =
                condition_rows.child(rect().key(draft.id).child(CustomLabelConditionEditor {
                    conditions: conditions.clone(),
                    draft,
                    connector,
                }));
        }

        let mut add_conditions = conditions.clone();
        let mut next_id = next_condition_id.clone();
        let add_condition = rect()
            .padding((6., 10., 6., 10.))
            .corner_radius(6.)
            .background(DARK.panel)
            .border(Border::new().fill(DARK.divider).width(1.))
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| {
                let id = next_id();
                next_id.set(id.wrapping_add(1));
                let mut drafts = add_conditions.write();
                drafts.push(ConditionDraft {
                    id,
                    condition: LabelCondition::default(),
                });
            }))
            .child(label().text("Add condition").color(DARK.text));

        rect()
            .width(Size::fill())
            .spacing(12.)
            .padding(12.)
            .corner_radius(8.)
            .background(DARK.bg)
            .child(
                rect()
                    .width(Size::fill())
                    .horizontal()
                    .content(Content::Flex)
                    .cross_align(Alignment::Center)
                    .spacing(10.)
                    .child(
                        Input::new(name)
                            .placeholder("Label name")
                            .compact()
                            .width(Size::flex(1.))
                            .theme_colors(label_input_colors()),
                    )
                    .child(color_rows)
                    .child(mode_picker)
                    .child(delete),
            )
            .child(condition_rows)
            .child(add_condition)
            .child(save)
    }
}

#[derive(PartialEq)]
struct CustomLabelConditionEditor {
    conditions: State<Vec<ConditionDraft>>,
    draft: ConditionDraft,
    connector: &'static str,
}

impl Component for CustomLabelConditionEditor {
    fn render(&self) -> impl IntoElement {
        let condition_id = self.draft.id;

        let mut field_conditions = self.conditions.clone();
        let field_picker = DropdownSelect {
            selected: match self.draft.condition.field {
                LabelField::From => 0,
                LabelField::To => 1,
                LabelField::Subject => 2,
            },
            options: FIELD_OPTIONS,
            on_select: EventHandler::new(move |index: usize| {
                let mut drafts = field_conditions.write();
                if let Some(draft) = drafts.iter_mut().find(|draft| draft.id == condition_id) {
                    draft.condition.field = match index {
                        1 => LabelField::To,
                        2 => LabelField::Subject,
                        _ => LabelField::From,
                    };
                }
            }),
        };

        let mut operator_conditions = self.conditions.clone();
        let operator_picker = DropdownSelect {
            selected: match self.draft.condition.operator {
                LabelOperator::Contains => 0,
                LabelOperator::DoesNotContain => 1,
                LabelOperator::Equals => 2,
            },
            options: OPERATOR_OPTIONS,
            on_select: EventHandler::new(move |index: usize| {
                let mut drafts = operator_conditions.write();
                if let Some(draft) = drafts.iter_mut().find(|draft| draft.id == condition_id) {
                    draft.condition.operator = match index {
                        1 => LabelOperator::DoesNotContain,
                        2 => LabelOperator::Equals,
                        _ => LabelOperator::Contains,
                    };
                }
            }),
        };

        let value = use_state(|| self.draft.condition.value.clone());
        let mut value_conditions = self.conditions.clone();
        let on_validate = EventHandler::new(move |validator: InputValidator| {
            let updated_value = validator.text().to_string();
            let mut drafts = value_conditions.write();
            if let Some(draft) = drafts.iter_mut().find(|draft| draft.id == condition_id) {
                draft.condition.value = updated_value;
            }
        });

        let mut remove_conditions = self.conditions.clone();
        let remove = rect()
            .padding((5., 8., 5., 8.))
            .corner_radius(6.)
            .background(DARK.panel)
            .border(Border::new().fill(DARK.divider).width(1.))
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| {
                remove_conditions
                    .write()
                    .retain(|draft| draft.id != condition_id);
            }))
            .child(label().text("Remove").color(DARK.text));

        rect()
            .width(Size::fill())
            .horizontal()
            .content(Content::Flex)
            .cross_align(Alignment::Center)
            .spacing(6.)
            .child(
                label()
                    .text(self.connector)
                    .width(Size::px(34.))
                    .color(DARK.muted)
                    .font_size(11.),
            )
            .child(field_picker)
            .child(operator_picker)
            .child(
                Input::new(value)
                    .placeholder("Condition")
                    .compact()
                    .width(Size::flex(1.))
                    .on_validate(on_validate)
                    .theme_colors(label_input_colors()),
            )
            .child(remove)
    }
}

#[derive(PartialEq)]
struct DropdownSelect {
    selected: usize,
    options: &'static [&'static str],
    on_select: EventHandler<usize>,
}

impl Component for DropdownSelect {
    fn render(&self) -> impl IntoElement {
        let open = use_state(|| false);
        let hovered_option = use_state(|| None);
        let selected = self.selected.min(self.options.len().saturating_sub(1));
        let mut toggle = open.clone();
        let option_width = self
            .options
            .iter()
            .map(|option| option.chars().count())
            .max()
            .unwrap_or_default() as f32
            * 8.
            + 18.;
        let trigger_width = self.options[selected].chars().count() as f32 * 8. + 36.;
        let menu_width = option_width.max(trigger_width);
        let button = rect()
            .padding((6., 8., 6., 8.))
            .corner_radius(6.)
            .background(DARK.panel)
            .border(Border::new().fill(DARK.divider).width(1.))
            .horizontal()
            .cross_align(Alignment::Center)
            .spacing(6.)
            .cursor(CursorIcon::Pointer)
            .on_press(EventHandler::new(move |_| toggle.set(!toggle())))
            .child(label().text(self.options[selected]).color(DARK.text))
            .child(icon(CHEVRON_DOWN, 12., DARK.muted));

        let mut menu = rect()
            .layer(Layer::Overlay)
            .position(Position::new_absolute().top(34.).left(0.))
            .width(Size::px(menu_width))
            .vertical()
            .corner_radius(6.)
            .background(DARK.panel)
            .border(Border::new().fill(DARK.divider).width(1.));
        for (index, option) in self.options.iter().enumerate() {
            let mut close = open.clone();
            let mut hover_enter = hovered_option.clone();
            let mut hover_leave = hovered_option.clone();
            let on_select = self.on_select.clone();
            menu = menu.child(
                rect()
                    .width(Size::fill())
                    .height(Size::px(32.))
                    .padding((0., 8., 0., 8.))
                    .corner_radius(6.)
                    .background(if index == selected {
                        DARK.selected
                    } else if hovered_option() == Some(index) {
                        DARK.hover
                    } else {
                        DARK.panel
                    })
                    .cross_align(Alignment::Center)
                    .cursor(CursorIcon::Pointer)
                    .on_pointer_enter(move |_| hover_enter.set(Some(index)))
                    .on_pointer_leave(move |_| hover_leave.set(None))
                    .on_press(EventHandler::new(move |_| {
                        on_select.call(index);
                        close.set(false);
                    }))
                    .child(label().text(*option).color(if index == selected {
                        DARK.accent
                    } else {
                        DARK.text
                    })),
            );
        }

        let mut dropdown = rect().width(Size::auto()).child(button);
        if open() {
            let mut close_from_outside = open.clone();
            let backdrop = rect()
                .layer(Layer::Overlay)
                .position(Position::new_global().top(0.).left(0.))
                .width(Size::window_percent(100.))
                .height(Size::window_percent(100.))
                .on_press(EventHandler::new(move |_| close_from_outside.set(false)));
            dropdown = dropdown.child(backdrop).child(menu);
        }
        dropdown
    }
}

fn label_input_colors() -> InputColorsThemePartial {
    InputColorsThemePartial::new()
        .color(DARK.text)
        .placeholder_color(DARK.muted)
        .background(Color::from(DARK.panel))
        .focus_background(Color::from(DARK.panel))
        .border_fill(Color::from(DARK.divider))
        .focus_border_fill(Color::from(DARK.accent))
}
