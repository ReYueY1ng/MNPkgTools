pub(crate) mod crn_decomp;
pub(crate) mod crn_unpacker;
use super::crnlib::{CrnFormat, CrnTextureInfo};
use crate::bcn;
use crate::{decode_etc1, decode_etc2_rgb, decode_etc2_rgba8};
extern crate alloc;

struct CrunchDecodeHandler {
    format: CrnFormat,
    dxt_data: alloc::vec::Vec<u8>,
    /// Bytes one face of the requested level occupies inside `dxt_data`.
    face_size: usize,
    faces: usize,
}

fn unity_crunch_unpack_level(
    data: &[u8],
    data_size: u32,
    level_index: u32,
) -> Result<CrunchDecodeHandler, &'static str> {
    let mut tex_info: CrnTextureInfo = CrnTextureInfo::default();
    if !tex_info.crnd_get_texture_info(data, data_size) {
        return Err("Invalid crunch texture encoding.");
    }
    let faces = tex_info.faces as usize;
    if faces == 0 {
        return Err("Crunch texture has no faces.");
    }
    let mut p_context: crn_unpacker::CrnUnpacker<'_> =
        crn_decomp::crnd_unpack_begin(data, data_size)?;
    let width = core::cmp::max(1, tex_info.width >> level_index);
    let height = core::cmp::max(1, tex_info.height >> level_index);
    let blocks_x: u32 = core::cmp::max(1, (width + 3) >> 2);
    let blocks_y: u32 = core::cmp::max(1, (height + 3) >> 2);
    let row_pitch: u32 = blocks_x * crn_decomp::crnd_get_bytes_per_dxt_block(&mut tex_info.format)?;
    let face_size: u32 = row_pitch * blocks_y;
    let total_size: u32 = face_size * faces as u32;
    match p_context.crnd_unpack_level(total_size, row_pitch, level_index) {
        Ok(res) => Ok(CrunchDecodeHandler {
            format: tex_info.format,
            dxt_data: res,
            face_size: face_size as usize,
            faces,
        }),
        Err(err) => Err(err),
    }
}

fn decode_unity_crunch_payload(
    format: &CrnFormat,
    dxt_data: &[u8],
    width: usize,
    height: usize,
    image: &mut [u32],
) -> Result<(), &'static str> {
    match format {
        CrnFormat::Dxt1 => bcn::decode_bc1(dxt_data, width, height, image),

        CrnFormat::Etc1 | CrnFormat::Etc1s => decode_etc1(dxt_data, width, height, image),

        CrnFormat::CCrnfmtDxt5
        | CrnFormat::Dxt5CcxY
        | CrnFormat::Dxt5XGbr
        | CrnFormat::Dxt5Agbr
        | CrnFormat::Dxt5XGxR => bcn::decode_bc3(dxt_data, width, height, image),

        CrnFormat::Dxt5a => bcn::decode_bc4(dxt_data, width, height, image),

        CrnFormat::DxnXy | CrnFormat::DxnYx => bcn::decode_bc5(dxt_data, width, height, image),

        CrnFormat::Etc2 => decode_etc2_rgb(dxt_data, width, height, image),

        CrnFormat::Etc2a | CrnFormat::Etc2as => {
            decode_etc2_rgba8(dxt_data, width, height, image)
        }

        _ => Err("Invalid crunch format."),
    }
}

/// Unpack level 0 of a **Unity** Crunch texture to raw DXT blocks, for the
/// `crn2dxt` helper (`tools/crn2dxt`) that the frozen Python oracle shells out
/// to (`python/reference/texture_decoder.py::decompress_crn`). The oracle
/// reads `<w:u32><h:u32><bytes_per_block:u32>` little-endian followed by the
/// block data and then does its own DXT1/DXT5 -> RGBA step, so the block bytes
/// are what cross the process boundary.
///
/// **Local addition, not upstream** (upstream exposes only the RGBA decoders).
/// It lives beside [`decode_unity_crunch`] because the game's block textures
/// are Unity Crunch: the plain `crunch::decode_crunch` path rejects them with
/// `Failed to decord DXT5 Texture` while this one decodes the same container.
///
/// Returns `(width, height, bytes_per_block, level-0 blocks)`; same container
/// rules and failure strings as [`decode_unity_crunch`].
pub fn decode_unity_crunch_dxt_level0(
    data: &[u8],
) -> Result<(u32, u32, u32, alloc::vec::Vec<u8>), &'static str> {
    unpack_level0_blocks(data)
}

/// Unpack level 0 to the raw block bytes, sharing the checks above.
pub fn unpack_level0_blocks(
    data: &[u8],
) -> Result<(u32, u32, u32, alloc::vec::Vec<u8>), &'static str> {
    let mut tex_info: CrnTextureInfo = CrnTextureInfo::default();
    if !tex_info.crnd_get_texture_info(data, data.len() as u32) {
        return Err("Invalid crunch texture encoding.");
    }
    let bytes_per_block = tex_info.bytes_per_block;
    let (width, height) = (tex_info.width, tex_info.height);
    let handler = unity_crunch_unpack_level(data, data.len() as u32, 0)?;
    if handler.faces != 1 {
        return Err("Texture2D must only have 1 number of faces.");
    }
    Ok((width, height, bytes_per_block, handler.dxt_data))
}

pub fn decode_unity_crunch(
    data: &[u8],
    width: usize,
    height: usize,
    image: &mut [u32],
) -> Result<(), &'static str> {
    let handler = unity_crunch_unpack_level(data, data.len() as u32, 0)?;
    if handler.faces != 1 {
        return Err("Texture2D must only have 1 number of faces.");
    }
    decode_unity_crunch_payload(&handler.format, &handler.dxt_data, width, height, image)
}

/// Decode **every face** of a Unity Crunch texture into one image, the faces laid
/// out left to right (`image` row pitch = `width * faces`). Returns the face count.
pub fn decode_unity_crunch_faces(
    data: &[u8],
    width: usize,
    height: usize,
    image: &mut [u32],
) -> Result<usize, &'static str> {
    let handler = unity_crunch_unpack_level(data, data.len() as u32, 0)?;
    let faces = handler.faces;
    let pitch = width * faces;
    if image.len() < pitch * height {
        return Err("Destination buffer is too small for all faces.");
    }
    let mut face = alloc::vec![0u32; width * height];
    for f in 0..faces {
        let start = f * handler.face_size;
        decode_unity_crunch_payload(
            &handler.format,
            &handler.dxt_data[start..start + handler.face_size],
            width,
            height,
            &mut face,
        )?;
        for y in 0..height {
            let dst = y * pitch + f * width;
            image[dst..dst + width].copy_from_slice(&face[y * width..(y + 1) * width]);
        }
    }
    Ok(faces)
}
