//! Rainbow Engine asset container format parsing and texture decoding.
//!
//! Container types:
//!   0x02 = Texture (107-byte header with width/height/mipmaps, native GPU data)
//!   0x01 = Serialized data (payload_size at offset 4)

use std::io::Cursor;

use byteorder::{BigEndian, LittleEndian, ReadBytesExt};
use image::ImageFormat;

/// Metadata parsed from a Rainbow Engine asset container header.
#[derive(Debug, Clone)]
pub struct ContainerMeta {
    pub container_type: u32,
    pub width: u32,
    pub height: u32,
    pub payload_size: u32,
    pub asset_type: u32,
    pub mipmap_count: u32,
    /// `m_ImageCount` at +0x2C: 1 for a plain texture, 6 for a cubemap.
    pub image_count: u32,
    pub header_size: usize,
}

/// Resource-class word at +0x08 (`Rainbow_Texture2D_ReadAsset` writes it for every
/// texture). Meshes and skeleton animations share the 12×u32 header, the outer
/// magic and the 107-byte size, but put their own class here (`0x4A74xxxx`).
pub const TEXTURE_CLASS: u32 = 0x0772_0004;

/// Parse Rainbow Engine asset container header.
///
/// Returns `(header_size, payload_size, meta)` or `None` if `data` is not a
/// recognised container.
pub fn parse_container(data: &[u8]) -> Option<(usize, usize, ContainerMeta)> {
    if data.len() < 48 {
        return None;
    }

    let mut c = Cursor::new(data);
    let type_id = c.read_u32::<LittleEndian>().ok()?;
    if type_id != 1 && type_id != 2 {
        return None;
    }

    if type_id == 2 {
        // Texture container: 12 × u32 header
        // h[0]=2, h[1]=outer magic 0x59A21C2C (also discriminates false positives),
        // h[5] = width, h[6] = height, h[7] = payload_size,
        // h[8] = asset_type, h[9] = mipmap_count, h[11] = image count
        let mut h = [0u32; 12];
        let mut c2 = Cursor::new(data);
        for slot in &mut h {
            *slot = c2.read_u32::<LittleEndian>().ok()?;
        }

        if h[1] != 0x59A2_1C2C {
            return None;
        }

        let width = h[5];
        let height = h[6];
        let _payload_size_field = h[7];
        let asset_type = h[8];
        let mipmap_count = h[9];

        // Reject false positives (raw data beginning with u32 2): plausible
        // texture dimensions only.
        if width == 0 || width > 16_384 || height == 0 || height > 16_384 {
            return None;
        }

        // Texture data always starts at fixed offset 107. The `payload_size`
        // field (h[7]) is the exact data size; the file may carry 0-3 bytes
        // of trailing padding (observed +1B for BC3, +3B for CRN), so the
        // real payload extends to the end of the file.
        let header_size = 107;
        let real_payload = data.len() - 107;

        let meta = ContainerMeta {
            container_type: type_id,
            width,
            height,
            payload_size: real_payload as u32,
            asset_type,
            mipmap_count,
            image_count: h[11],
            header_size,
        };
        Some((header_size, real_payload, meta))
    } else {
        // Type 1: serialized — payload_size at offset 4
        let payload_size =
            u32::from_le_bytes(data[4..8].try_into().ok()?);

        if payload_size == 0 || (payload_size as usize) > data.len() {
            return None;
        }
        let header_size = data.len() - payload_size as usize;
        if header_size < 8 || header_size > data.len() {
            return None;
        }

        let meta = ContainerMeta {
            container_type: type_id,
            width: 0,
            height: 0,
            payload_size,
            asset_type: 0,
            mipmap_count: 0,
            image_count: 1,
            header_size,
        };
        Some((header_size, payload_size as usize, meta))
    }
}

/// Strip the container header and return the raw payload slice.
/// If `data` is not a container, returns `data` unchanged.
pub fn strip_container(data: &[u8]) -> &[u8] {
    match parse_container(data) {
        Some((header_size, _payload_size, _meta)) => &data[header_size..],
        None => data,
    }
}

/// Why a texture container did not turn into a PNG.
///
/// [`Self::is_expected`] marks the reasons that are normal and must stay silent
/// (a non-container payload, a mesh/skanim class word, no pixel dimensions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeSkip {
    /// Not a type-2 container (a serialized asset or a raw payload).
    NotAContainer,
    /// Type-2 container whose class word is not [`TEXTURE_CLASS`] (mesh, skanim, …).
    NotATexture,
    /// A texture container declaring zero width or height.
    EmptyImage,
    /// A texture class whose `asset_type` has no decoder here.
    UnsupportedFormat(u32),
    /// A supported format whose payload is shorter than that format needs.
    TruncatedPayload,
    /// The decoder itself refused the payload (ASTC/CRN/BC7, or PNG encoding).
    DecodeFailed,
}

impl DecodeSkip {
    /// True for the reasons a run should not warn about.
    pub fn is_expected(self) -> bool {
        matches!(self, Self::NotAContainer | Self::NotATexture | Self::EmptyImage)
    }
}

impl std::fmt::Display for DecodeSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAContainer => write!(f, "not a texture container"),
            Self::NotATexture => write!(f, "not a texture (class word is not {TEXTURE_CLASS:#010X})"),
            Self::EmptyImage => write!(f, "zero width or height"),
            Self::UnsupportedFormat(t) => write!(f, "unsupported texture format {t:#04X}"),
            Self::TruncatedPayload => write!(f, "payload shorter than the format needs"),
            Self::DecodeFailed => write!(f, "the decoder refused the payload"),
        }
    }
}

impl From<std::io::Error> for DecodeSkip {
    fn from(_: std::io::Error) -> Self {
        Self::DecodeFailed
    }
}

/// How [`decode_texture_with`] treats a texture whose decoded alpha channel is
/// 0 for every pixel.
#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeOptions {
    /// Keep the decoded zeros. Off by default: such a texture is written opaque,
    /// see [`DecodedTexture::opaque_zero_alpha`].
    pub keep_zero_alpha: bool,
}

/// A texture that decoded to a PNG, plus how its alpha channel was read.
#[derive(Debug, Clone)]
pub struct DecodedTexture {
    /// The PNG bytes.
    pub png: Vec<u8>,
    /// The decoded alpha was 0 on every pixel and was written as 255 instead.
    ///
    /// Crunch stores a constant alpha channel as a *single* endpoint, and many
    /// shipping textures carry that endpoint as 0 (measured: 1407 of 37873
    /// images of the `miniworddata110` dump tree — nearly all `asset_type` 0x1D
    /// with a one-entry alpha palette of 0, the rest raw RGBA32 whose source
    /// alpha is 0). Decoded faithfully they are fully transparent, which every
    /// viewer draws as blank — but the engine never sources alpha from them
    /// (entity/block textures are drawn by opaque materials), so the readable
    /// form is the opaque image with the decoded RGB untouched.
    /// [`DecodeOptions::keep_zero_alpha`] asks for the exact decoded alpha.
    pub opaque_zero_alpha: bool,
}

/// Decode a type-2 texture container to PNG bytes.
///
/// Supported formats (`asset_type` = the engine's `TextureFormat`):
///   0x01 = Alpha8    (1 byte/pixel grayscale)
///   0x03 = RGB24     (3 bytes/pixel)
///   0x04 = RGBA32    (4 bytes/pixel)
///   0x05 = ARGB32    (4 bytes/pixel, byte order A,R,G,B)
///   0x0E = BGRA32    (4 bytes/pixel, byte order B,G,R,A)
///   0x11 = RGBAHalf  (R16G16B16A16_FLOAT, 8 bytes/pixel)
///   0x19 = BC7_UNORM (16 bytes/4x4 block)
///   0x1D = CRN       (Unity Crunch, "Hx" magic at offset 107)
///   0x30 = ASTC 4x4  (16 bytes/4x4 block)
///   0x32 = ASTC 6x6  (16 bytes/6x6 block)
///   0x3F = R8        (1 byte/pixel grayscale)
///
/// Only the base mip level is decoded, and the result is vertically flipped
/// (the raw GPU streams are bottom-up). A cubemap becomes one image: a 6-face cube
/// map is laid out as a cross (4×3 tiles), any other face count as a strip.
///
/// A texture whose alpha decodes to 0 everywhere is written opaque unless
/// `opts.keep_zero_alpha` is set — see [`DecodedTexture::opaque_zero_alpha`].
pub fn decode_texture_with(data: &[u8], opts: DecodeOptions) -> Result<DecodedTexture, DecodeSkip> {
    let (_hdr_size, _pay_size, meta) = parse_container(data).ok_or(DecodeSkip::NotAContainer)?;
    if meta.container_type != 2 {
        return Err(DecodeSkip::NotAContainer);
    }

    // Non-texture resources (mesh, skanim, …) reuse this header shape; without
    // this gate their fields are reinterpreted as width/height/asset_type and
    // every mesh reports a bogus texture format.
    let class = data
        .get(8..12)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes);
    if class != Some(TEXTURE_CLASS) {
        return Err(DecodeSkip::NotATexture);
    }

    let w = meta.width;
    let h = meta.height;
    if w == 0 || h == 0 {
        return Err(DecodeSkip::EmptyImage);
    }
    let num_pixels = (w as usize) * (h as usize);

    // ── CRN (Unity Crunch) path ──────────────────────────────────────
    // Magic 0x48 0x78 at byte offset 107.
    let mut crn_refused = false;
    if data.len() >= 130 && data[107] == 0x48 && data[108] == 0x78 {
        if data.len() < 107 + 20 {
            return Err(DecodeSkip::TruncatedPayload);
        }
        let mut c = Cursor::new(&data[107..]);
        let _magic = c.read_u16::<BigEndian>()?;
        let _hdr_size = c.read_u16::<BigEndian>()?;
        let _hdr_crc16 = c.read_u16::<BigEndian>()?;
        let _data_size = c.read_u32::<BigEndian>()?;
        let _data_crc16 = c.read_u16::<BigEndian>()?;
        let crn_w = c.read_u16::<BigEndian>()?;
        let crn_h = c.read_u16::<BigEndian>()?;
        let _levels = data[107 + 16];
        let faces = data[107 + 17] as usize;
        let _format = data[107 + 18];

        if faces == 0 {
            return Err(DecodeSkip::DecodeFailed);
        }
        if crn_w as u32 != w || crn_h as u32 != h {
            return Err(DecodeSkip::DecodeFailed);
        }

        let crn_start = 107;
        // The CRN stream occupies everything from offset 107 to the end of
        // the file; the header's `data_size` is an internal (compressed)
        // payload size and must not be used to trim the input.
        let crn_data = &data[crn_start..];

        // texture2ddecoder 0.1.2 panics (u32 underflow) on some DXT5 CRN
        // payloads; treat a panic as a decode failure and fall through.
        let hooked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if faces == 1 {
                let mut pixels = vec![0u32; num_pixels];
                texture2ddecoder::decode_unity_crunch(crn_data, w as usize, h as usize, &mut pixels)
                    .ok()?;
                Some(bgra_to_rgba_png(&pixels, w, h, opts)?)
            } else {
                // Cubemap: decode every face of the base level, then lay them out.
                let strip_w = w as usize * faces;
                let mut pixels = vec![0u32; strip_w * h as usize];
                let decoded = texture2ddecoder::decode_unity_crunch_faces(
                    crn_data,
                    w as usize,
                    h as usize,
                    &mut pixels,
                )
                .ok()?;
                if decoded != faces {
                    return None;
                }
                let faces_rgba: Vec<Vec<u8>> = (0..faces)
                    .map(|f| {
                        let mut face = Vec::with_capacity(num_pixels);
                        for y in 0..h as usize {
                            let row = y * strip_w + f * w as usize;
                            face.extend_from_slice(&pixels[row..row + w as usize]);
                        }
                        bgra_rows_to_rgba(&face, w as usize)
                    })
                    .collect();
                Some(cubemap_png(&faces_rgba, w as usize, h as usize, opts)?)
            }
        }));
        if let Ok(Some((png, opaque))) = hooked {
            return Ok(DecodedTexture { png, opaque_zero_alpha: opaque });
        }
        crn_refused = true;
    }

    // ── Raw texture path ─────────────────────────────────────────────
    if data.len() < 111 {
        return Err(DecodeSkip::TruncatedPayload);
    }
    // The asset header is `meta.header_size` (107 for CRN, 108 for raw
    // BC3/ETC streams) - must not hardcode 107.
    let payload = &data[meta.header_size..];

    let (png_bytes, opaque_zero_alpha): (Vec<u8>, bool) = match meta.asset_type {
        // RGBA32 — 4 bytes/pixel (raw data is bottom-up; flip rows)
        0x04 => {
            let need = num_pixels * 4;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut data = payload[..need].to_vec();
            flip_rows_bytes(&mut data, w as usize, 4);
            let img = image::RgbaImage::from_raw(w, h, data).ok_or(DecodeSkip::DecodeFailed)?;
            encode_texture_rgba(img, opts).ok_or(DecodeSkip::DecodeFailed)?
        }

        // ARGB32 — 4 bytes/pixel, ARGB byte order → convert to RGBA
        0x05 => {
            let need = num_pixels * 4;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut rgba = Vec::with_capacity(need);
            for px in payload[..need].chunks_exact(4) {
                // PIL 'ARGB' raw mode: [A, R, G, B]
                rgba.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
            }
            flip_rows_bytes(&mut rgba, w as usize, 4);
            let img = image::RgbaImage::from_raw(w, h, rgba).ok_or(DecodeSkip::DecodeFailed)?;
            encode_texture_rgba(img, opts).ok_or(DecodeSkip::DecodeFailed)?
        }

        // BGRA32 — 4 bytes/pixel, byte order B,G,R,A (engine: DXGI B8G8R8A8_UNORM,
        // uploaded unswizzled, so the file really is B,G,R,A)
        0x0E => {
            let need = num_pixels * 4;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut rgba = Vec::with_capacity(need);
            let (pixels, _) = payload[..need].as_chunks::<4>();
            for px in pixels {
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            flip_rows_bytes(&mut rgba, w as usize, 4);
            let img = image::RgbaImage::from_raw(w, h, rgba).ok_or(DecodeSkip::DecodeFailed)?;
            encode_texture_rgba(img, opts).ok_or(DecodeSkip::DecodeFailed)?
        }

        // RGBA Half — R16G16B16A16_FLOAT, 4 × f16 per pixel. Linear HDR values are
        // clamped to [0,1] and gamma-encoded for display. A cubemap decodes every
        // face (base level each) and is laid out as a cross.
        0x11 => {
            let faces = meta.image_count.max(1) as usize;
            let mut face_pixels = 0usize;
            for level in 0..meta.mipmap_count.max(1) {
                let lw = (w >> level).max(1) as usize;
                let lh = (h >> level).max(1) as usize;
                face_pixels += lw * lh;
            }
            let face_bytes = face_pixels * 8;
            if payload.len() < face_bytes * faces {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let faces_rgba: Vec<Vec<u8>> = (0..faces)
                .map(|f| {
                    decode_rgba_half_face(
                        &payload[f * face_bytes..(f + 1) * face_bytes],
                        w as usize,
                        h as usize,
                    )
                })
                .collect();
            cubemap_png(&faces_rgba, w as usize, h as usize, opts).ok_or(DecodeSkip::DecodeFailed)?
        }

        // RGB24 — 3 bytes/pixel
        0x03 => {
            let need = num_pixels * 3;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut data = payload[..need].to_vec();
            flip_rows_bytes(&mut data, w as usize, 3);
            let img = image::RgbImage::from_raw(w, h, data).ok_or(DecodeSkip::DecodeFailed)?;
            (encode_png_rgb(&img).ok_or(DecodeSkip::DecodeFailed)?, false)
        }

        // Alpha8 — 1 byte/pixel, grayscale
        0x01 => {
            let need = num_pixels;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut data = payload[..need].to_vec();
            flip_rows_bytes(&mut data, w as usize, 1);
            let img = image::GrayImage::from_raw(w, h, data).ok_or(DecodeSkip::DecodeFailed)?;
            (encode_png_gray(&img).ok_or(DecodeSkip::DecodeFailed)?, false)
        }

        // R8 — 1 byte/pixel grayscale
        0x3F => {
            let need = num_pixels;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut data = payload[..need].to_vec();
            flip_rows_bytes(&mut data, w as usize, 1);
            let img = image::GrayImage::from_raw(w, h, data).ok_or(DecodeSkip::DecodeFailed)?;
            (encode_png_gray(&img).ok_or(DecodeSkip::DecodeFailed)?, false)
        }

        // ASTC 4x4 — 16 bytes per 4x4 block (1 byte/pixel)
        0x30 => {
            let bw = w.div_ceil(4) as usize;
            let bh = h.div_ceil(4) as usize;
            let need = bw * bh * 16;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let hooked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut pixels = vec![0u32; num_pixels];
                texture2ddecoder::decode_astc_4_4(&payload[..need], w as usize, h as usize, &mut pixels)
                    .ok()?;
                bgra_to_rgba_png(&pixels, w, h, opts)
            }));
            match hooked {
                Ok(Some(tex)) => tex,
                _ => return Err(DecodeSkip::DecodeFailed),
            }
        }

        // ASTC 6x6 — 16 bytes per 6x6 block
        0x32 => {
            let bw = w.div_ceil(6) as usize;
            let bh = h.div_ceil(6) as usize;
            let need = bw * bh * 16;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let hooked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut pixels = vec![0u32; num_pixels];
                texture2ddecoder::decode_astc_6_6(&payload[..need], w as usize, h as usize, &mut pixels)
                    .ok()?;
                bgra_to_rgba_png(&pixels, w, h, opts)
            }));
            match hooked {
                Ok(Some(tex)) => tex,
                _ => return Err(DecodeSkip::DecodeFailed),
            }
        }

        // 0x19 = BC7_UNORM: 16 bytes/4x4 block (128-bit block, 8 bits/px).
        // Blocks are stored row-major; output is flipped at encode time.
        0x19 => {
            let bw = (w as usize + 3) / 4;
            let bh = (h as usize + 3) / 4;
            let need = bw * bh * 16;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut pixels = vec![0u32; num_pixels];
            texture2ddecoder::decode_bc7(&payload[..need], w as usize, h as usize, &mut pixels)
                .map_err(|_| DecodeSkip::DecodeFailed)?;
            bgra_to_rgba_png(&pixels, w, h, opts).ok_or(DecodeSkip::DecodeFailed)?
        }

        // BC1 (DXT1) payloads: exactly half a byte per pixel
        _other if payload.len() == num_pixels / 2 && num_pixels % 2 == 0 => {
            let bw = (w as usize + 3) / 4;
            let bh = (h as usize + 3) / 4;
            let need = bw * bh * 8;
            if payload.len() < need {
                return Err(DecodeSkip::TruncatedPayload);
            }
            let mut pixels = vec![0u32; num_pixels];
            texture2ddecoder::decode_bc1(&payload[..need], w as usize, h as usize, &mut pixels)
                .map_err(|_| DecodeSkip::DecodeFailed)?;
            bgra_to_rgba_png(&pixels, w, h, opts).ok_or(DecodeSkip::DecodeFailed)?
        }

        other => {
            return Err(if crn_refused {
                DecodeSkip::DecodeFailed
            } else {
                DecodeSkip::UnsupportedFormat(other)
            })
        }
    };

    Ok(DecodedTexture { png: png_bytes, opaque_zero_alpha })
}

/// [`decode_texture_with`] with the default options, for callers that only want
/// the PNG bytes.
pub fn decode_texture_checked(data: &[u8]) -> Result<Vec<u8>, DecodeSkip> {
    decode_texture_with(data, DecodeOptions::default()).map(|tex| tex.png)
}

/// [`decode_texture_checked`], for callers that do not report the reason.
pub fn decode_texture(data: &[u8]) -> Option<Vec<u8>> {
    decode_texture_checked(data).ok()
}

// ── helpers ───────────────────────────────────────────────────────────────

/// Vertically flip a row-major pixel buffer in place (bottom-up source -> top-down).
fn flip_rows_bytes(data: &mut [u8], width: usize, bpp: usize) {
    let row = width * bpp;
    if row == 0 || data.len() < row {
        return;
    }
    let nrows = data.len() / row;
    for y in 0..nrows / 2 {
        let top = y * row;
        let bottom = (nrows - 1 - y) * row;
        let (head, tail) = data.split_at_mut(bottom);
        head[top..top + row].swap_with_slice(&mut tail[..row]);
    }
}

/// Tile of each cube face on a 4×3 cross canvas, indexed by the stream's face
/// index. Measured, not assumed: the four side faces form the ring `f1 f4 f0 f5`
/// (left → right) with `f3` above and `f2` below the middle panel — every internal
/// seam is pixel-identical on the real corpus (`default_skybox`, `default_env`,
/// `cubemap_diamond`, `reflect_cubemap`, `skycube1..4`). Empty tiles stay transparent.
const CUBE_CROSS: [(usize, usize); 6] = [
    (2, 1),
    (0, 1),
    (1, 2),
    (1, 0),
    (1, 1),
    (3, 1),
];

/// Copy one face into a larger canvas at tile `(col, row)`.
fn blit_face(
    canvas: &mut [u8],
    canvas_w: usize,
    face: &[u8],
    w: usize,
    h: usize,
    col: usize,
    row: usize,
) {
    for y in 0..h {
        let dst = ((row * h + y) * canvas_w + col * w) * 4;
        canvas[dst..dst + w * 4].copy_from_slice(&face[y * w * 4..(y + 1) * w * 4]);
    }
}

/// Lay decoded `faces` out into one PNG: a 6-face cube map becomes a cross, any
/// other face count stays a single side-by-side strip.
fn cubemap_png(faces: &[Vec<u8>], w: usize, h: usize, opts: DecodeOptions) -> Option<(Vec<u8>, bool)> {
    if faces.is_empty() {
        return None;
    }
    let (canvas_w, canvas_h) = if faces.len() == 6 {
        (w * 4, h * 3)
    } else {
        (w * faces.len(), h)
    };
    let mut canvas = vec![0u8; canvas_w * canvas_h * 4];
    for (f, face) in faces.iter().enumerate() {
        if face.len() < w * h * 4 {
            return None;
        }
        let (col, row) = if faces.len() == 6 {
            CUBE_CROSS[f]
        } else {
            (f, 0)
        };
        blit_face(&mut canvas, canvas_w, face, w, h, col, row);
    }
    let img = image::RgbaImage::from_raw(canvas_w as u32, canvas_h as u32, canvas)?;
    encode_texture_rgba(img, opts)
}

/// One RGBAHalf face (base level) → top-down RGBA bytes.
///
/// Both the half→float conversion and the gamma curve are folded into a
/// 65536-entry lookup table: an HDR cubemap otherwise spends millions of
/// `powf` calls in this loop.
fn decode_rgba_half_face(face: &[u8], w: usize, h: usize) -> Vec<u8> {
    static LUT: std::sync::OnceLock<[u8; 65536]> = std::sync::OnceLock::new();
    let lut = LUT.get_or_init(|| {
        let mut table = [0u8; 65536];
        for (bits, slot) in table.iter_mut().enumerate() {
            let v = half_to_f32(bits as u16);
            *slot = (v.clamp(0.0, 1.0).powf(1.0 / 2.2) * 255.0 + 0.5) as u8;
        }
        table
    });
    let mut rgba = vec![0u8; w * h * 4];
    for (i, half) in face[..w * h * 8].as_chunks::<2>().0.iter().enumerate() {
        rgba[i] = lut[u16::from_le_bytes(*half) as usize];
    }
    flip_rows_bytes(&mut rgba, w, 4);
    rgba
}

/// Convert BGRA32 u32 pixels (from texture2ddecoder) to top-down RGBA bytes.
fn bgra_rows_to_rgba(bgra: &[u32], w: usize) -> Vec<u8> {
    let h = bgra.len() / w;
    let mut rgba = vec![0u8; bgra.len() * 4];
    for y in 0..h {
        let src = &bgra[(h - 1 - y) * w..(h - y) * w];
        let dst = &mut rgba[y * w * 4..(y + 1) * w * 4];
        for (px, out) in src.iter().zip(dst.chunks_exact_mut(4)) {
            out[0] = ((px >> 16) & 0xFF) as u8;
            out[1] = ((px >> 8) & 0xFF) as u8;
            out[2] = (px & 0xFF) as u8;
            out[3] = ((px >> 24) & 0xFF) as u8;
        }
    }
    rgba
}

/// Convert BGRA32 u32 pixels (from texture2ddecoder) to RGBA PNG bytes.
/// The decoder output is bottom-up; flip rows before encoding.
fn bgra_to_rgba_png(bgra: &[u32], w: u32, h: u32, opts: DecodeOptions) -> Option<(Vec<u8>, bool)> {
    let rgba = bgra_rows_to_rgba(bgra, w as usize);
    let img = image::RgbaImage::from_raw(w, h, rgba)?;
    encode_texture_rgba(img, opts)
}

/// Encode an RGBA texture image, applying the zero-alpha policy.
///
/// A texture whose alpha is 0 on every pixel draws as nothing in every viewer,
/// while the engine's opaque materials never sample that alpha: write it opaque
/// and report it. `opts.keep_zero_alpha` keeps the decoded zeros (and then the
/// flag is never set).
fn encode_texture_rgba(mut img: image::RgbaImage, opts: DecodeOptions) -> Option<(Vec<u8>, bool)> {
    let raw = img.as_mut();
    let promote = !opts.keep_zero_alpha
        && !raw.is_empty()
        && raw.chunks_exact(4).all(|px| px[3] == 0);
    if promote {
        for px in raw.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }
    Some((encode_png(&img)?, promote))
}

fn encode_png(img: &image::RgbaImage) -> Option<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png).ok()?;
    Some(buf.into_inner())
}

fn encode_png_rgb(img: &image::RgbImage) -> Option<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png).ok()?;
    Some(buf.into_inner())
}

fn encode_png_gray(img: &image::GrayImage) -> Option<Vec<u8>> {
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Png).ok()?;
    Some(buf.into_inner())
}

/// IEEE 754 binary16 -> f32 (subnormals, infinities and NaN included).
fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((h >> 10) & 0x1F) as i32;
    let man = (h & 0x3FF) as f32;
    let v = if exp == 0 {
        man * 2f32.powi(-24)
    } else if exp == 31 {
        if man == 0.0 {
            f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        (1.0 + man / 1024.0) * 2f32.powi(exp - 15)
    };
    sign * v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a type-2 container: 12 × u32 header + payload.
    fn container(class: u32, asset_type: u32, w: u32, h: u32, mips: u32, images: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for v in [
            2u32,
            0x59A2_1C2C,
            class,
            0x0002_D90C,
            0,
            w,
            h,
            payload.len() as u32,
            asset_type,
            mips,
            1,
            images,
        ] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        assert_eq!(out.len(), 48, "header must be shorter than the 107-byte payload offset");
        out.extend_from_slice(&[0u8; 107 - 48]);
        out.extend_from_slice(payload);
        out
    }

    fn rgba_of(png: &[u8]) -> image::RgbaImage {
        image::load_from_memory(png).expect("valid PNG").to_rgba8()
    }

    #[test]
    fn skip_reasons_separate_expected_from_reportable() {
        let mesh = container(0x4A74_0004, 0x0F, 12659, 1, 1, 1, &[0u8; 32]);
        assert_eq!(decode_texture_checked(&mesh), Err(DecodeSkip::NotATexture));
        assert!(DecodeSkip::NotATexture.is_expected());

        assert_eq!(decode_texture_checked(b"not a container"), Err(DecodeSkip::NotAContainer));
        assert!(DecodeSkip::NotAContainer.is_expected());

        let unknown = container(TEXTURE_CLASS, 0x22, 4, 4, 1, 1, &[0u8; 37]);
        assert_eq!(
            decode_texture_checked(&unknown),
            Err(DecodeSkip::UnsupportedFormat(0x22))
        );
        assert!(!DecodeSkip::UnsupportedFormat(0x22).is_expected());

        let truncated = container(TEXTURE_CLASS, 0x04, 4, 4, 1, 1, &[0u8; 32]);
        assert_eq!(decode_texture_checked(&truncated), Err(DecodeSkip::TruncatedPayload));
        assert!(!DecodeSkip::TruncatedPayload.is_expected());
    }

    #[test]
    fn bgra32_swaps_red_and_blue_and_flips_rows() {
        // 2x2 image stored bottom-up: the first row in the payload is the BOTTOM
        // image row, so decoding must place it last.
        let bottom = [10u8, 20, 30, 40, 50, 60, 70, 80];
        let top = [90u8, 100, 110, 120, 130, 140, 150, 160];
        let mut payload = bottom.to_vec();
        payload.extend_from_slice(&top);
        let data = container(TEXTURE_CLASS, 0x0E, 2, 2, 1, 1, &payload);
        let png = decode_texture(&data).expect("0x0E decodes");
        let img = rgba_of(&png);
        assert_eq!(img.get_pixel(0, 0).0, [110, 100, 90, 120], "payload row 2 is the top row");
        assert_eq!(img.get_pixel(1, 0).0, [150, 140, 130, 160]);
        assert_eq!(img.get_pixel(0, 1).0, [30, 20, 10, 40], "payload row 1 is the bottom row");
        assert_eq!(img.get_pixel(1, 1).0, [70, 60, 50, 80]);
    }

    #[test]
    fn rgba_half_is_tonemapped_into_rgba() {
        let mut payload = Vec::new();
        for v in [0x3C00u16, 0x3800, 0x0000, 0x3C00, 0x4400, 0x3800, 0x3C00, 0xBC00] {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        let data = container(TEXTURE_CLASS, 0x11, 2, 1, 1, 1, &payload);
        let png = decode_texture(&data).expect("0x11 decodes");
        let img = rgba_of(&png);
        assert_eq!(img.get_pixel(0, 0).0, [255, 186, 0, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [255, 186, 255, 0]);
    }

    fn f32_to_half(v: f32) -> u16 {
        match v {
            0.0 => 0x0000,
            0.5 => 0x3800,
            1.0 => 0x3C00,
            other => panic!("test oracle only encodes 0.0/0.5/1.0, got {other}"),
        }
    }

    #[test]
    fn rgba_half_cubemap_strips_all_faces() {
        // Two 2x1 faces, one mip level each: face 0 opaque red, face 1 opaque blue.
        let mut payload = Vec::new();
        for v in [0x3C00u16, 0x0000, 0x0000, 0x3C00, 0x3C00, 0x0000, 0x0000, 0x3C00] {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        for v in [0x0000u16, 0x0000, 0x3C00, 0x3C00, 0x0000, 0x0000, 0x3C00, 0x3C00] {
            payload.extend_from_slice(&v.to_le_bytes());
        }
        let data = container(TEXTURE_CLASS, 0x11, 2, 1, 1, 2, &payload);
        let png = decode_texture(&data).expect("0x11 cubemap decodes");
        let img = rgba_of(&png);
        assert_eq!(img.dimensions(), (4, 1), "a non-6 face count stays a strip");
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(2, 0).0, [0, 0, 255, 255]);
        assert_eq!(img.get_pixel(3, 0).0, [0, 0, 255, 255]);
    }

    #[test]
    fn six_face_cubemap_becomes_a_cross() {
        let colors: [[f32; 3]; 6] = [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.5, 0.5, 0.5],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 1.0],
        ];
        let mut payload = Vec::new();
        for c in colors {
            for v in [c[0], c[1], c[2], 1.0] {
                payload.extend_from_slice(&f32_to_half(v).to_le_bytes());
            }
        }
        let data = container(TEXTURE_CLASS, 0x11, 1, 1, 1, 6, &payload);
        let png = decode_texture(&data).expect("0x11 cross decodes");
        let img = rgba_of(&png);
        assert_eq!(img.dimensions(), (4, 3), "six faces are laid out as a 4x3 cross");
        let expect = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [186, 186, 186, 255],
            [255, 255, 0, 255],
            [0, 255, 255, 255],
        ];
        for (f, want) in expect.iter().enumerate() {
            let (col, row) = CUBE_CROSS[f];
            assert_eq!(
                img.get_pixel(col as u32, row as u32).0,
                *want,
                "face {f} must sit at cross tile ({col}, {row})"
            );
        }
        for unused in [(0u32, 0u32), (3, 0), (0, 2), (3, 2)] {
            assert_eq!(img.get_pixel(unused.0, unused.1).0, [0, 0, 0, 0], "unused tile");
        }
    }

    #[test]
    fn rgba_half_cubemap_without_every_face_is_refused() {
        let mut payload = Vec::new();
        for _ in 0..8 {
            payload.extend_from_slice(&0x3C00u16.to_le_bytes());
        }
        let data = container(TEXTURE_CLASS, 0x11, 2, 1, 1, 2, &payload);
        assert!(decode_texture(&data).is_none(), "one face of two is short");
    }

    #[test]
    fn r8_decodes_as_grayscale() {
        let payload = [10u8, 20, 30, 40];
        let data = container(TEXTURE_CLASS, 0x3F, 2, 2, 1, 1, &payload);
        let png = decode_texture(&data).expect("0x3F decodes");
        let img = image::load_from_memory(&png).expect("valid PNG").to_luma8();
        assert_eq!(img.get_pixel(0, 0).0, [30]);
        assert_eq!(img.get_pixel(1, 0).0, [40]);
        assert_eq!(img.get_pixel(0, 1).0, [10]);
    }

    #[test]
    fn malformed_astc_is_rejected_without_panicking() {
        let short = container(TEXTURE_CLASS, 0x30, 4, 4, 1, 1, &[0x5Au8; 8]);
        assert!(decode_texture(&short).is_none(), "truncated payload must be refused");
        let garbage = container(TEXTURE_CLASS, 0x30, 4, 4, 1, 1, &[0x5Au8; 16]);
        let _ = decode_texture(&garbage);
        let garbage = container(TEXTURE_CLASS, 0x32, 6, 6, 1, 1, &[0x5Au8; 16]);
        let _ = decode_texture(&garbage);
    }

    #[test]
    fn non_texture_class_containers_are_not_decoded() {
        // A .mesh entry: same header shape, resource class 0x4A740004.
        let data = container(0x4A74_0004, 0x0F, 12659, 1, 0, 0, &[0u8; 32]);
        assert!(parse_container(&data).is_some(), "still stripped as a container");
        assert!(decode_texture(&data).is_none(), "but never treated as a texture");
    }

    #[test]
    fn half_to_f32_covers_the_specials() {
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert_eq!(half_to_f32(0x3C00), 1.0);
        assert_eq!(half_to_f32(0x3800), 0.5);
        assert_eq!(half_to_f32(0xC000), -2.0);
        assert_eq!(half_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(half_to_f32(0x7C00), f32::INFINITY);
        assert!(half_to_f32(0x7E00).is_nan());
    }

    #[test]
    fn a_uniformly_zero_alpha_channel_is_written_opaque() {
        // The shipping CRN textures of this shape carry a one-entry alpha palette
        // of 0; decoded faithfully they are blank in every viewer.
        let payload: Vec<u8> = [
            10u8, 20, 30, 0, 40, 50, 60, 0, // bottom row (source is bottom-up)
            70, 80, 90, 0, 100, 110, 120, 0,
        ]
        .to_vec();
        let data = container(TEXTURE_CLASS, 0x04, 2, 2, 1, 1, &payload);
        let tex = decode_texture_with(&data, DecodeOptions::default()).expect("0x04 decodes");
        assert!(tex.opaque_zero_alpha, "the zero alpha channel must be reported");
        let img = rgba_of(&tex.png);
        assert!(img.pixels().all(|p| p.0[3] == 255), "blank output is the bug being fixed");
        assert_eq!(img.get_pixel(0, 0).0, [70, 80, 90, 255], "RGB is untouched");
        assert_eq!(img.get_pixel(0, 1).0, [10, 20, 30, 255], "and still bottom-up flipped");
    }

    #[test]
    fn keep_zero_alpha_preserves_the_decoded_zeros() {
        let payload: Vec<u8> = [1u8, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0].to_vec();
        let data = container(TEXTURE_CLASS, 0x04, 2, 2, 1, 1, &payload);
        let opts = DecodeOptions { keep_zero_alpha: true };
        let tex = decode_texture_with(&data, opts).expect("0x04 decodes");
        assert!(!tex.opaque_zero_alpha, "the opt-out must not claim to have promoted");
        let img = rgba_of(&tex.png);
        assert!(img.pixels().all(|p| p.0[3] == 0), "--keep-zero-alpha keeps the zeros");
    }

    #[test]
    fn partly_transparent_alpha_is_left_alone() {
        // A texture with any nonzero alpha carries real alpha data: do not touch it.
        let payload: Vec<u8> = [1u8, 2, 3, 0, 4, 5, 6, 128, 7, 8, 9, 255, 10, 11, 12, 7].to_vec();
        let data = container(TEXTURE_CLASS, 0x04, 2, 2, 1, 1, &payload);
        let tex = decode_texture_with(&data, DecodeOptions::default()).expect("0x04 decodes");
        assert!(!tex.opaque_zero_alpha);
        let img = rgba_of(&tex.png);
        let alphas: Vec<u8> = img.pixels().map(|p| p.0[3]).collect();
        assert!(alphas.contains(&0) && alphas.contains(&128) && alphas.contains(&7));
    }

    #[test]
    fn an_opaque_texture_is_never_flagged() {
        let payload: Vec<u8> = [1u8, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255].to_vec();
        let data = container(TEXTURE_CLASS, 0x0E, 2, 2, 1, 1, &payload);
        let tex = decode_texture_with(&data, DecodeOptions::default()).expect("0x0E decodes");
        assert!(!tex.opaque_zero_alpha);
        assert!(rgba_of(&tex.png).pixels().all(|p| p.0[3] == 255));
    }
}
