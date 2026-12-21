use winit::dpi::PhysicalPosition;

use super::gap::GapGesture;

// Interaction and brush state.

const DEFAULT_STROKE_WIDTH: f32 = 2.2;
const DEFAULT_STROKE_COLOR: [u8; 4] = [255, 255, 255, 255];

// Number keys 1-9 select these colours. Slot 1 intentionally preserves the
// original white brush; replace slots 2-9 with the palette you prefer.
pub const STROKE_PALETTE: &[[u8; 4]] = &[
    DEFAULT_STROKE_COLOR, // 1: default white
    [255, 96, 96, 255],   // 2: placeholder
    [255, 176, 64, 255],  // 3: placeholder
    [232, 220, 80, 255],  // 4: placeholder
    [88, 196, 120, 255],  // 5: placeholder
    [64, 196, 196, 255],  // 6: placeholder
    [88, 136, 248, 255],  // 7: placeholder
    [168, 112, 232, 255], // 8: placeholder
    [232, 112, 184, 255], // 9: placeholder
];

// Gesture state is represented by one mutually-exclusive mode. Data that only
// exists during a gesture lives in that variant, so impossible combinations
// (for example drawing and panning simultaneously) cannot be represented.
#[derive(Default)]
pub enum InteractionMode {
    #[default]
    Idle,
    Drawing {
        points: Vec<[f32; 2]>,
        rendered: usize,
        // Freeze the colour at pointer-down so changing the selected palette
        // while drawing only affects the next stroke.
        color: [u8; 4],
    },
    Erasing,
    Selecting {
        origin: [f32; 2],
    },
    MovingSelection {
        origin: PhysicalPosition<f64>,
    },
    Spacing(GapGesture),
    Panning {
        origin: [i32; 2],
        pointer_origin: [f64; 2],
        offset: [i32; 2],
    },
}

// Keyboard modifiers are independent inputs, not interaction modes: Shift,
// Space and the tool key may legitimately be held in combination.
#[derive(Default)]
pub struct HeldInputs {
    pub space: bool,
    pub shift: bool,
    pub control: bool,
    pub erase: bool,
    pub invert: bool,
}

pub struct Interaction {
    pub mode: InteractionMode,
    pub inputs: HeldInputs,
    pub stroke_color: [u8; 4],
    pub stroke_width: f32,
}

impl Default for Interaction {
    fn default() -> Self {
        Self {
            mode: InteractionMode::Idle,
            inputs: HeldInputs::default(),
            stroke_color: DEFAULT_STROKE_COLOR,
            stroke_width: DEFAULT_STROKE_WIDTH,
        }
    }
}
