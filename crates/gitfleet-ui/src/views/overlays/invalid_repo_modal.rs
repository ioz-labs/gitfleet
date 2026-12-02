//! "Repository became invalid" prompt: shown when the opened repository's folder was deleted,
//! renamed or moved outside GitFleet (or is no longer a Git repository).

use crate::app::types::InvalidRepoPrompt;
use crate::app::{GitFleetApp, Message};
use crate::icons;
use crate::theme::{self, Palette, icon_size, layout, pad, space, type_scale};
use iced::widget::{Space, button, column, container, opaque, row, text};
use iced::{Alignment, Element, Length};

impl GitFleetApp {
    pub(crate) fn view_invalid_repo_modal<'a>(
        &'a self,
        p: Palette,
        prompt: &'a InvalidRepoPrompt,
    ) -> Element<'a, Message> {
        let path_str = gitfleet_core::strip_windows_verbatim_prefix(&prompt.path)
            .display()
            .to_string();

        let body = column![
            row![
                container(icons::alert_triangle(icon_size::MD + 2.0, p.warning_fg))
                    .padding(7)
                    .style(theme::pill_box(p.warning_bg, p.warning_fg, p.warning_fg)),
                text(format!(
                    "The opened repository '{}' became invalid.",
                    prompt.name
                ))
                .size(type_scale::TITLE)
                .color(p.text_primary),
            ]
            .spacing(space::MD)
            .align_y(Alignment::Center),
            text("This could mean that the repository at")
                .size(type_scale::BODY)
                .color(p.text_secondary),
            container(
                text(path_str)
                    .size(type_scale::CODE)
                    .font(theme::CODE_FONT)
                    .color(p.text_primary),
            )
            .padding([8, 12])
            .width(Length::Fill)
            .style(theme::section_panel_box(p)),
            text("was removed, renamed or moved outside GitFleet. Files on disk are never touched by these actions.")
                .size(type_scale::BODY)
                .color(p.text_secondary),
            row![
                button(text("Locate…").size(type_scale::BODY))
                    .padding(pad::BTN_MD)
                    .style(theme::subtle_btn(p))
                    .on_press(Message::InvalidRepoLocate),
                Space::with_width(Length::Fill),
                button(text("Remove Repository").size(type_scale::BODY))
                    .padding(pad::BTN_MD)
                    .style(theme::danger_btn(p))
                    .on_press(Message::InvalidRepoRemove),
                button(text("Close Repository").size(type_scale::BODY))
                    .padding(pad::BTN_MD)
                    .style(theme::primary_btn(p))
                    .on_press(Message::InvalidRepoClose),
                button(text("Cancel").size(type_scale::BODY))
                    .padding(pad::BTN_MD)
                    .style(theme::subtle_btn(p))
                    .on_press(Message::InvalidRepoCancel),
            ]
            .spacing(space::SM)
            .align_y(Alignment::Center),
        ]
        .spacing(space::MD);

        let modal = opaque(
            container(body)
                .padding(pad::MODAL)
                .width(Length::Fixed(layout::MODAL_SM.max(560.0)))
                .style(theme::modal_box(p)),
        );

        let centered = container(modal)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(theme::backdrop_box);

        theme::overlay_backdrop(centered, Message::InvalidRepoCancel)
    }
}
