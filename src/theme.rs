//! Cores e botões do Transmuta: cinza escuro com laranja.
use super::*;

const fn gray(v: u8) -> Color { Color::from_rgb(v, v, v) }
pub fn panel() -> Color { gray(26) }
pub fn group() -> Color { gray(31) }
pub fn field() -> Color { gray(16) }
pub fn button() -> Color { gray(60) }
pub fn text() -> Color { gray(215) }
pub fn weak() -> Color { gray(145) }
pub fn accent() -> Color { Color::from_rgb(232, 145, 70) }
/// Laranja escuro: o que está selecionado.
pub fn selected() -> Color { Color::from_rgb(110, 68, 34) }

pub fn apply() {
    app::background(26, 26, 26);
    app::background2(16, 16, 16);
    app::foreground(215, 215, 215);
    app::set_selection_color(110, 68, 34);
    app::set_visible_focus(false);
    app::set_frame_border_radius_max(6);
}

pub fn button_style(b: &mut Button) {
    b.set_frame(FrameType::RFlatBox);
    b.set_down_frame(FrameType::RFlatBox);
    b.set_color(button());
    b.set_selection_color(gray(90));
    b.set_label_size(15);
}

/// O botão principal: laranja com letra preta.
pub fn primary(b: &mut Button) {
    button_style(b);
    b.set_color(accent());
    b.set_selection_color(Color::from_rgb(255, 184, 102));
    b.set_label_color(Color::Black);
}

/// Botão de um par "este ou aquele".
pub fn toggle(b: &mut Button, on: bool) {
    b.set_color(if on { selected() } else { button() });
    b.set_label_color(if on { Color::White } else { text() });
    b.redraw();
}

pub fn choice_style(c: &mut Choice) {
    c.set_frame(FrameType::RFlatBox);
    c.set_down_frame(FrameType::RFlatBox);
    c.set_color(button());
    c.set_label_size(15);
    c.set_text_size(15);
    // por cima do desenho padrão, que tem borda em relevo
    c.draw(|c| {
        use fltk::draw::*;
        set_draw_color(panel());
        draw_rectf(c.x(), c.y(), c.w(), c.h());
        set_draw_color(button());
        draw_rounded_rectf(c.x(), c.y(), c.w(), c.h(), 6);
        set_draw_color(if c.active_r() { text() } else { gray(110) });
        set_font(Font::Helvetica, 15);
        draw_text2(&c.choice().unwrap_or_default(), c.x() + 8, c.y(), c.w() - 28, c.h(), Align::Left | Align::Clip);
        let (x, y) = (c.x() + c.w() - 15, c.y() + c.h() / 2);
        draw_polygon(x - 5, y - 3, x + 5, y - 3, x, y + 4);
    });
}

pub fn check_style(c: &mut CheckButton) {
    c.set_label_size(15);
    c.set_selection_color(accent());
}
