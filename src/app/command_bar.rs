use font8x8::{BASIC_FONTS, LATIN_FONTS, UnicodeFonts};
use tiny_skia::Pixmap;

use crate::app::PixelRect;

const COMMAND_BAR_HEIGHT: u32 = 48;
const COMMAND_FONT_SCALE: u32 = 2;
const COMMAND_GLYPH_ADVANCE: usize = 18;
const COMMAND_MAX_INPUT_BYTES: usize = 1024;

// The command bar is intentionally tiny: winit handles text input and a
// built-in 8x8 bitmap font is painted directly into a small framebuffer strip.
// It has no document/rendering dependencies and is only drawn while active.
#[derive(Default)]
pub struct CommandBar {
    pub active: bool,
    pub input: String,
    pub cursor: usize,
    pub preedit: String,
    pub message: Option<String>,
}

impl CommandBar {
    pub fn insert_text(&mut self, text: &str) -> bool {
        let remaining = COMMAND_MAX_INPUT_BYTES.saturating_sub(self.input.len());
        if remaining == 0 || text.is_empty() {
            return false;
        }

        // Common text input contains no control characters. Insert its largest
        // UTF-8-safe prefix directly, avoiding a temporary String per keystroke.
        if !text.chars().any(char::is_control) {
            let mut accepted_len = 0;
            for character in text.chars() {
                let next_len = accepted_len + character.len_utf8();
                if next_len > remaining {
                    break;
                }
                accepted_len = next_len;
            }
            if accepted_len == 0 {
                return false;
            }
            self.input.insert_str(self.cursor, &text[..accepted_len]);
            self.cursor += accepted_len;
            self.message = None;
            return true;
        }

        // IME commits containing control characters use this filtering path.
        let mut filtered = String::new();
        for character in text.chars().filter(|character| !character.is_control()) {
            if filtered.len() + character.len_utf8() > remaining {
                break;
            }
            filtered.push(character);
        }
        if filtered.is_empty() {
            return false;
        }
        self.input.insert_str(self.cursor, &filtered);
        self.cursor += filtered.len();
        self.message = None;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let previous = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        self.input.drain(previous..self.cursor);
        self.cursor = previous;
        self.message = None;
        true
    }

    // Ctrl+Backspace removes preceding whitespace and then the preceding
    // non-whitespace run. All indices are UTF-8 character boundaries.
    pub fn backspace_word(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let mut start = self.cursor;
        while let Some((index, character)) = self.input[..start].char_indices().next_back() {
            if !character.is_whitespace() {
                break;
            }
            start = index;
        }
        while let Some((index, character)) = self.input[..start].char_indices().next_back() {
            if character.is_whitespace() {
                break;
            }
            start = index;
        }
        if start == self.cursor {
            return false;
        }
        self.input.drain(start..self.cursor);
        self.cursor = start;
        self.message = None;
        true
    }

    pub fn delete_forward(&mut self) -> bool {
        if self.cursor >= self.input.len() {
            return false;
        }
        let next = self.input[self.cursor..]
            .chars()
            .next()
            .map(|ch| self.cursor + ch.len_utf8())
            .unwrap_or(self.cursor);
        self.input.drain(self.cursor..next);
        self.message = None;
        true
    }

    pub fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0);
        true
    }

    pub fn move_right(&mut self) -> bool {
        if self.cursor >= self.input.len() {
            return false;
        }
        self.cursor = self.input[self.cursor..]
            .chars()
            .next()
            .map(|ch| self.cursor + ch.len_utf8())
            .unwrap_or(self.input.len());
        true
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.input.clear();
        self.cursor = 0;
        self.preedit.clear();
        self.message = None;
    }
}

pub fn command_bar_rect(width: u32, height: u32) -> PixelRect {
    let bar_height = height.min(COMMAND_BAR_HEIGHT);
    PixelRect {
        x0: 0,
        y0: height.saturating_sub(bar_height),
        x1: width,
        y1: height,
    }
}

fn fill_pixmap_rect(pixmap: &mut Pixmap, rect: PixelRect, color: [u8; 4]) {
    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    let x0 = (rect.x0 as usize).min(width);
    let x1 = (rect.x1 as usize).min(width);
    let y0 = (rect.y0 as usize).min(height);
    let y1 = (rect.y1 as usize).min(height);
    let data = pixmap.data_mut();
    for y in y0..y1 {
        for x in x0..x1 {
            let index = (y * width + x) * 4;
            data[index..index + 4].copy_from_slice(&color);
        }
    }
}

fn draw_bitmap_text(
    pixmap: &mut Pixmap,
    text: &str,
    x: i32,
    y: i32,
    scale: u32,
    color: [u8; 4],
    clip: PixelRect,
) {
    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    let clip_x0 = clip.x0 as i32;
    let clip_x1 = clip.x1 as i32;
    let clip_y0 = clip.y0 as i32;
    let clip_y1 = clip.y1 as i32;
    let scale = scale.max(1) as i32;
    let data = pixmap.data_mut();

    for (character_index, character) in text.chars().enumerate() {
        let glyph = BASIC_FONTS
            .get(character)
            .or_else(|| LATIN_FONTS.get(character))
            .unwrap_or_else(|| BASIC_FONTS.get('?').unwrap_or([0; 8]));
        let glyph_x = x + character_index as i32 * (8 * scale + scale);

        for (row, bits) in glyph.iter().enumerate() {
            for column in 0..8 {
                if *bits & (1_u8 << column) == 0 {
                    continue;
                }
                for dy in 0..scale {
                    let py = y + row as i32 * scale + dy;
                    if py < clip_y0 || py >= clip_y1 || py < 0 || py >= height as i32 {
                        continue;
                    }
                    for dx in 0..scale {
                        let px = glyph_x + column * scale + dx;
                        if px < clip_x0 || px >= clip_x1 || px < 0 || px >= width as i32 {
                            continue;
                        }
                        let index = (py as usize * width + px as usize) * 4;
                        data[index..index + 4].copy_from_slice(&color);
                    }
                }
            }
        }
    }
}

pub fn draw_command_bar(pixmap: &mut Pixmap, command_bar: &CommandBar) -> PixelRect {
    let width = pixmap.width();
    let height = pixmap.height();
    let rect = command_bar_rect(width, height);
    fill_pixmap_rect(pixmap, rect, [27, 30, 37, 255]);

    if rect.y0 < rect.y1 {
        fill_pixmap_rect(
            pixmap,
            PixelRect {
                x0: rect.x0,
                y0: rect.y0,
                x1: rect.x1,
                y1: rect.y0.saturating_add(1),
            },
            [82, 96, 116, 255],
        );
    }

    let text_y = rect.y0 as i32 + 8;
    let prefix_x = 14;
    draw_bitmap_text(
        pixmap,
        ":",
        prefix_x,
        text_y,
        COMMAND_FONT_SCALE,
        [132, 184, 255, 255],
        rect,
    );

    let text_x = 34_i32;
    let cursor_columns = command_bar.input[..command_bar.cursor].chars().count();
    let cursor_offset = cursor_columns.saturating_mul(COMMAND_GLYPH_ADVANCE);
    let available_width = width.saturating_sub(text_x.max(0) as u32 + 16) as usize;
    let scroll =
        cursor_offset.saturating_sub(available_width.saturating_sub(COMMAND_GLYPH_ADVANCE));

    draw_bitmap_text(
        pixmap,
        &command_bar.input,
        text_x - scroll as i32,
        text_y,
        COMMAND_FONT_SCALE,
        [226, 231, 239, 255],
        rect,
    );

    if !command_bar.preedit.is_empty() {
        let preedit_x = text_x + cursor_offset as i32 - scroll as i32;
        draw_bitmap_text(
            pixmap,
            &command_bar.preedit,
            preedit_x,
            text_y,
            COMMAND_FONT_SCALE,
            [150, 210, 220, 255],
            rect,
        );
    }

    let cursor_x = text_x + cursor_offset as i32 - scroll as i32;
    fill_pixmap_rect(
        pixmap,
        PixelRect {
            x0: cursor_x.max(rect.x0 as i32) as u32,
            y0: rect.y0.saturating_add(8),
            x1: (cursor_x + 2).max(rect.x0 as i32).min(rect.x1 as i32) as u32,
            y1: rect.y0.saturating_add(25).min(rect.y1),
        },
        [132, 184, 255, 255],
    );

    let hint = command_bar
        .message
        .as_deref()
        .unwrap_or("saveas <relative-path>    Enter: run    Esc: cancel");
    let hint_color = if command_bar.message.is_some() {
        [255, 145, 128, 255]
    } else {
        [145, 154, 168, 255]
    };
    draw_bitmap_text(pixmap, hint, 14, rect.y0 as i32 + 32, 1, hint_color, rect);

    rect
}
