//! Pure DMI sprite-sheet metadata, PNG decoding/encoding, BYOND `/icon` pixel
//! operations, and DMI frame cropping with zero VM/runtime dependencies.
#![forbid(unsafe_code)]

pub mod dmi;
pub mod icon_frame;
pub mod icons;

pub use icons::{
    apply_matrix, blend_color, blend_px, color_text, decode_icon, dir_index, encode_dmi,
    parse_color, AlphaMask, Blend, ColorMatrix, Icon, Pixels, Sprite, RGBA,
};
