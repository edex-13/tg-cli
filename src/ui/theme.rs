//! Shared focus and selection styling for prompts and the dashboard.
use inquire::ui::{Attributes, Color, RenderConfig, StyleSheet, Styled};

pub fn initialize() {
    inquire::set_global_render_config(prompt_config(colors_enabled()));
}

fn colors_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::env::var("TERM").as_deref() != Ok("dumb")
}

fn prompt_config(colors: bool) -> RenderConfig<'static> {
    let mut config = RenderConfig::empty();
    config.canceled_prompt_indicator = Styled::new("cancelado");
    config.answered_prompt_prefix = Styled::new("✓");
    config.highlighted_option_prefix = Styled::new("❯");
    config.selected_checkbox = Styled::new("[✓]");
    config.scroll_up_prefix = Styled::new("↑");
    config.scroll_down_prefix = Styled::new("↓");
    if colors {
        let selected = StyleSheet::new()
            .with_bg(Color::Black)
            .with_fg(Color::LightCyan)
            .with_attr(Attributes::BOLD);
        config.selected_option = Some(selected);
        config.highlighted_option_prefix =
            config.highlighted_option_prefix.with_style_sheet(selected);
        config.prompt_prefix = Styled::new("?").with_fg(Color::LightCyan);
        config.prompt = StyleSheet::new().with_attr(Attributes::BOLD);
        config.answered_prompt_prefix = config.answered_prompt_prefix.with_fg(Color::LightGreen);
        config.selected_checkbox = config.selected_checkbox.with_fg(Color::LightGreen);
        config.unselected_checkbox = config.unselected_checkbox.with_fg(Color::DarkGrey);
        config.help_message = StyleSheet::new().with_fg(Color::DarkGrey);
        config.answer = StyleSheet::new().with_fg(Color::LightCyan);
        config.error_message = RenderConfig::default_colored().error_message;
    }
    config
}

/// Repository rows already carry semantic colors; keep those intact while
/// highlighting their branch/name and the cursor badge.
pub fn repository_prompt() -> RenderConfig<'static> {
    let mut config = prompt_config(colors_enabled());
    if config.selected_option.is_some() {
        config.selected_option = Some(
            StyleSheet::new()
                .with_fg(Color::LightCyan)
                .with_attr(Attributes::BOLD),
        );
    }
    config
}
