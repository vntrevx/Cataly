//! Presentation only. Windows owns focus, keyboard navigation, radio state and accessible names.
use winsafe::{self as win, COLORREF as Color, co, gui, prelude::*};

use super::{HIDDEN, WIDTH, tr};

// Scale the whole layout together. A 1366 × 768 display at 125% must still
// have room for the title bar, taskbar and bottom row of actions.
pub(super) fn px(value: i32) -> i32 {
    static SCALE: std::sync::LazyLock<i32> = std::sync::LazyLock::new(|| {
        let system = gui::dpi_x(1000); // Establish DPI awareness before reading screen metrics.
        let max_x = win::GetSystemMetrics(co::SM::CXFULLSCREEN) - 16;
        let max_y = win::GetSystemMetrics(co::SM::CYFULLSCREEN) - 16;
        system
            .min(1000 * max_x / WIDTH)
            .min(1000 * max_y / super::HEIGHT)
    });
    (value * *SCALE + 500) / 1000
}

pub(super) fn point(x: i32, y: i32) -> (i32, i32) {
    (px(x), px(y))
}

const INK: Color = Color::from_rgb(34, 28, 43);
const MUTED: Color = Color::from_rgb(84, 79, 96);
const ACCENT: Color = Color::from_rgb(166, 32, 83);
const TINT: Color = Color::from_rgb(255, 241, 246);
const EDGE: Color = Color::from_rgb(218, 215, 224);
const WHITE: Color = Color::from_rgb(255, 255, 255);
const LIGHT: Color = Color::from_rgb(247, 247, 250);

fn rect(x: i32, y: i32, w: i32, h: i32) -> win::RECT {
    win::RECT {
        left: px(x),
        top: px(y),
        right: px(x + w),
        bottom: px(y + h),
    }
}

fn fill(dc: &win::HDC, bounds: win::RECT, color: Color) -> win::SysResult<()> {
    let brush = win::HBRUSH::CreateSolidBrush(color)?;
    dc.FillRect(bounds, &brush)
}

fn panel(
    dc: &win::HDC,
    bounds: win::RECT,
    bg: Color,
    edge: Color,
    diameter: i32,
) -> win::SysResult<()> {
    let pen = win::HPEN::CreatePen(co::PS::SOLID, px(1), edge)?;
    let brush = win::HBRUSH::CreateSolidBrush(bg)?;
    let _stroke = dc.SelectObject(&*pen)?;
    let _fill = dc.SelectObject(&*brush)?;
    dc.RoundRect(bounds, point(diameter, diameter).into())
}

fn line(dc: &win::HDC, color: Color, points: &[(i32, i32)]) -> win::SysResult<()> {
    let pen = win::HPEN::CreatePen(co::PS::SOLID, px(2), color)?;
    let _stroke = dc.SelectObject(&*pen)?;
    if let Some((&(x, y), rest)) = points.split_first() {
        dc.MoveToEx(px(x), px(y), None)?;
        for &(x, y) in rest {
            dc.LineTo(px(x), px(y))?;
        }
    }
    Ok(())
}

fn text(
    dc: &win::HDC,
    value: &str,
    mut bounds: win::RECT,
    mut size: i32,
    color: Color,
    format: co::DT,
) -> win::SysResult<()> {
    if value.is_empty() {
        return Ok(());
    }
    loop {
        let mut lf = win::LOGFONT::new_face(-px(size.abs()), tr("Segoe UI", "Malgun Gothic"));
        lf.lfCharSet = if *super::KOREAN {
            co::CHARSET::HANGUL
        } else {
            co::CHARSET::DEFAULT
        };
        if size < 0 {
            lf.lfWeight = co::FW::BOLD;
        }
        let font = win::HFONT::CreateFontIndirect(&lf)?;
        let _font = dc.SelectObject(&*font)?;
        // GDI can wrap an explicit two-line hint onto a third line, especially with
        // Korean fallback fonts. Measure with the selected font and actual DPI.
        if size > 13 && format.has(co::DT::WORDBREAK) {
            let mut needed = bounds;
            dc.DrawText(value, &mut needed, format | co::DT::CALCRECT)?;
            if needed.bottom > bounds.bottom || needed.right > bounds.right {
                size -= 1;
                continue;
            }
        }
        let old_mode = dc.SetBkMode(co::BKMODE::TRANSPARENT)?;
        let old_color = dc.SetTextColor(color)?;
        let result = dc.DrawText(value, &mut bounds, format | co::DT::END_ELLIPSIS);
        dc.SetTextColor(old_color)?;
        dc.SetBkMode(old_mode)?;
        result?;
        return Ok(());
    }
}

fn single() -> co::DT {
    co::DT::SINGLELINE | co::DT::VCENTER | co::DT::NOPREFIX
}

// Respect nonstandard system palettes rather than painting brand colors over them.
fn system_palette() -> bool {
    win::GetSysColor(co::COLOR::WINDOW) != WHITE
        || win::GetSysColor(co::COLOR::WINDOWTEXT) != Color::from_rgb(0, 0, 0)
}

#[derive(Clone, Copy)]
pub(super) enum Label {
    Heading,
    Hint,
    Caption,
    Step(u8),
    Feature(u8),
}

impl Label {
    fn draw(self, dc: &win::HDC, bounds: win::RECT, title: &str) -> win::SysResult<()> {
        let system = system_palette();
        let fg = if system {
            win::GetSysColor(co::COLOR::WINDOWTEXT)
        } else {
            INK
        };
        let body = if system { fg } else { MUTED };
        fill(dc, bounds, win::GetSysColor(co::COLOR::WINDOW))?;
        match self {
            Self::Heading => text(dc, title, bounds, -26, fg, single()),
            Self::Hint => text(
                dc,
                title,
                bounds,
                16,
                body,
                co::DT::WORDBREAK | co::DT::NOPREFIX,
            ),
            Self::Caption => text(dc, title, bounds, -14, body, single()),
            Self::Step(step) => {
                let current = title.starts_with('•');
                let done = title.starts_with('✓');
                let color = if system {
                    fg
                } else if current || done {
                    ACCENT
                } else {
                    MUTED
                };
                let circle = if current || done {
                    color
                } else if system {
                    win::GetSysColor(co::COLOR::WINDOW)
                } else {
                    LIGHT
                };
                let digit = if current || done {
                    win::GetSysColor(co::COLOR::WINDOW)
                } else {
                    color
                };
                panel(
                    dc,
                    rect(0, 4, 26, 26),
                    circle,
                    if current || done || system {
                        color
                    } else {
                        EDGE
                    },
                    26,
                )?;
                if done {
                    line(dc, digit, &[(7, 17), (11, 21), (19, 12)])?;
                } else {
                    text(
                        dc,
                        &step.to_string(),
                        rect(0, 4, 26, 26),
                        -14,
                        digit,
                        single() | co::DT::CENTER,
                    )?;
                }
                let mut name = bounds;
                name.left += px(34);
                if step < 3 {
                    // The connector disappears with its step on maintenance screens.
                    name.right -= px(53);
                    let mut connector = bounds;
                    connector.left = name.right;
                    connector.top = px(17);
                    connector.bottom = connector.top + px(1);
                    fill(dc, connector, EDGE)?;
                }
                text(
                    dc,
                    title.trim_start_matches(['•', '✓', ' ']),
                    name,
                    -14,
                    color,
                    single(),
                )
            }
            Self::Feature(index) => feature(dc, index, title, fg, body),
        }
    }
}

fn feature(dc: &win::HDC, index: u8, content: &str, fg: Color, body: Color) -> win::SysResult<()> {
    let (name, note) = content.split_once('\n').unwrap_or((content, ""));
    let (color, tile) = match index {
        0 => (ACCENT, TINT),
        1 => (Color::from_rgb(70, 76, 176), Color::from_rgb(239, 240, 255)),
        _ => (Color::from_rgb(12, 116, 91), Color::from_rgb(228, 248, 240)),
    };
    let (color, tile) = if system_palette() {
        (fg, win::GetSysColor(co::COLOR::WINDOW))
    } else {
        (color, tile)
    };
    panel(dc, rect(0, 11, 48, 48), tile, tile, 20)?;
    match index {
        0 => {
            line(
                dc,
                color,
                &[
                    (22, 23),
                    (25, 32),
                    (34, 35),
                    (25, 38),
                    (22, 47),
                    (19, 38),
                    (10, 35),
                    (19, 32),
                    (22, 23),
                ],
            )?;
            line(dc, color, &[(33, 21), (33, 29)])?;
            line(dc, color, &[(29, 25), (37, 25)])?;
        }
        1 => {
            line(
                dc,
                color,
                &[
                    (17, 42),
                    (13, 42),
                    (13, 25),
                    (35, 25),
                    (35, 42),
                    (24, 42),
                    (17, 47),
                    (17, 42),
                ],
            )?;
            for x in [19, 24, 29] {
                fill(dc, rect(x - 1, 33, 3, 3), color)?;
            }
        }
        _ => {
            panel(dc, rect(12, 23, 25, 25), color, color, 25)?;
            line(dc, tile, &[(18, 35), (22, 39), (31, 30)])?;
        }
    }
    text(dc, name, rect(65, 8, WIDTH - 132, 26), -17, fg, single())?;
    text(dc, note, rect(65, 35, WIDTH - 132, 26), 15, body, single())
}

pub(super) fn set(label: &gui::Label, value: &str) -> win::SysResult<()> {
    // STATIC can paint its stock font synchronously on WM_SETTEXT, bypassing WM_PAINT.
    label.hwnd().SetWindowText(value)?;
    label.hwnd().InvalidateRect(None, false)
}

pub(super) fn label(
    window: &gui::WindowMain,
    kind: Label,
    title: &str,
    xy: (i32, i32),
    size: (i32, i32),
) -> gui::Label {
    let control = gui::Label::new(
        window,
        gui::LabelOpts {
            text: title,
            position: point(xy.0, xy.1),
            size: point(size.0, size.1),
            window_style: HIDDEN,
            control_style: co::SS::NOPREFIX,
            ..Default::default()
        },
    );
    let copy = control.clone();
    control.on_subclass().wm(co::WM::PAINT, move |_| {
        let hwnd = copy.hwnd();
        let paint = hwnd.BeginPaint()?;
        kind.draw(&paint, hwnd.GetClientRect()?, &hwnd.GetWindowText()?)?;
        Ok(0)
    });
    control
}

pub(super) fn brand(window: &gui::WindowMain) {
    let _icon = gui::Label::new(
        window,
        gui::LabelOpts {
            text: "#101",
            position: point(30, 18),
            size: point(32, 32),
            control_style: co::SS::ICON | co::SS::CENTERIMAGE,
            ..Default::default()
        },
    );
    let copy = window.clone();
    window.on().wm(co::WM::PAINT, move |_| {
        let dc = copy.hwnd().BeginPaint()?;
        let ink = if system_palette() {
            win::GetSysColor(co::COLOR::WINDOWTEXT)
        } else {
            INK
        };
        text(&dc, "Cataly", rect(74, 11, 120, 44), -23, ink, single())?;
        for y in [68, super::FOOTER - 14] {
            fill(&dc, rect(0, y, WIDTH, 1), EDGE)?;
        }
        Ok(0)
    });
}

fn draw_button(
    draw: &win::NMCUSTOMDRAW,
    hwnd: &win::HWND,
    radio: Option<bool>,
    primary: bool,
) -> win::AnyResult<co::CDRF> {
    if draw.dwDrawStage != co::CDDS::PREPAINT || system_palette() {
        return Ok(co::CDRF::DODEFAULT);
    }
    let dc = &draw.hdc;
    let mut bounds = draw.rc;
    let title = hwnd.GetWindowText()?;
    let focus =
        draw.uItemState.has(co::CDIS::FOCUS) || win::HWND::GetFocus().as_ref() == Some(hwnd);
    let hot = draw.uItemState.has(co::CDIS::HOT);
    let pressed = draw.uItemState.has(co::CDIS::SELECTED);
    fill(dc, bounds, WHITE)?;
    if let Some(checked) = radio {
        let edge = if checked || focus { ACCENT } else { EDGE };
        let bg = if checked || pressed {
            TINT
        } else if hot {
            LIGHT
        } else {
            WHITE
        };
        panel(dc, bounds, bg, edge, 16)?;
        let r = rect(16, 15, 18, 18);
        panel(dc, r, WHITE, if checked { ACCENT } else { MUTED }, 18)?;
        if checked {
            panel(dc, rect(20, 19, 10, 10), ACCENT, ACCENT, 10)?;
        }
        let (heading, hint) = title.split_once('\n').unwrap_or((&title, ""));
        bounds.left += px(48);
        bounds.right -= px(12);
        let mut top = bounds;
        if !hint.is_empty() {
            top.top += px(2);
            top.bottom = bounds.top.midpoint(bounds.bottom);
            bounds.top = top.bottom;
            bounds.bottom -= px(2);
            text(dc, hint, bounds, 14, MUTED, single())?;
        }
        text(
            dc,
            heading,
            top,
            -16,
            if checked { ACCENT } else { INK },
            single(),
        )?;
    } else {
        let (bg, ink, edge) = if !hwnd.IsWindowEnabled() {
            (LIGHT, MUTED, EDGE)
        } else if primary {
            let color = if pressed {
                INK
            } else if hot {
                Color::from_rgb(137, 21, 63)
            } else {
                ACCENT
            };
            (color, WHITE, color)
        } else {
            (
                if pressed || hot { TINT } else { WHITE },
                INK,
                if hot { ACCENT } else { EDGE },
            )
        };
        panel(dc, bounds, bg, edge, 16)?;
        text(
            dc,
            &title,
            bounds,
            -15,
            ink,
            co::DT::CENTER | co::DT::SINGLELINE | co::DT::VCENTER,
        )?;
    }
    if focus {
        let mut ring = draw.rc;
        ring.left += px(4);
        ring.right -= px(4);
        ring.top += px(3);
        ring.bottom -= px(3);
        dc.DrawFocusRect(ring)?;
    }
    Ok(co::CDRF::SKIPDEFAULT)
}

pub(super) fn style_button(button: &gui::Button, primary: bool) {
    let copy = button.clone();
    button
        .on()
        .nm_custom_draw(move |draw| draw_button(draw, copy.hwnd(), None, primary));
}

pub(super) fn style_card(radio: &gui::RadioButton) {
    let copy = radio.clone();
    radio.on().nm_custom_draw(move |draw| {
        draw_button(draw, copy.hwnd(), Some(copy.is_selected()), false)
    });
}
