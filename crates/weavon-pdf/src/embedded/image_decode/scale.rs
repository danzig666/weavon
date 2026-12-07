//! Dimension budgeting and premultiplied-alpha box downscaling.

use super::super::image::{Failure, MAX_DIMENSION, MAX_IMAGE_BYTES, skip};

/// Computes output dimensions fitting within `MAX_DIMENSION` per side and
/// `max_bytes` total decoded output (`out_channels + has_alpha` bytes/pixel).
pub(in super::super) fn target_dimensions(
    width: u32,
    height: u32,
    out_channels: usize,
    has_alpha: bool,
    max_bytes: usize,
) -> Result<(u32, u32), Failure> {
    let bpp = out_channels + usize::from(has_alpha);
    let cap = max_bytes.min(MAX_IMAGE_BYTES);
    if cap < bpp {
        return skip(format!(
            "the decoded image needs more than {MAX_IMAGE_BYTES} bytes"
        ));
    }
    let mut scale = 1.0f64;
    if width > MAX_DIMENSION {
        scale = scale.min(f64::from(MAX_DIMENSION) / f64::from(width));
    }
    if height > MAX_DIMENSION {
        scale = scale.min(f64::from(MAX_DIMENSION) / f64::from(height));
    }
    let mut dst_w = ((f64::from(width) * scale).floor() as u32).clamp(1, MAX_DIMENSION);
    let mut dst_h = ((f64::from(height) * scale).floor() as u32).clamp(1, MAX_DIMENSION);
    let needed = (dst_w as usize)
        .saturating_mul(dst_h as usize)
        .saturating_mul(bpp);
    if needed > cap {
        let ratio = (cap as f64 / needed as f64).sqrt();
        dst_w = ((f64::from(dst_w) * ratio).floor() as u32).max(1);
        dst_h = ((f64::from(dst_h) * ratio).floor() as u32).max(1);
        while (dst_w as usize)
            .saturating_mul(dst_h as usize)
            .saturating_mul(bpp)
            > cap
        {
            if dst_w >= dst_h && dst_w > 1 {
                dst_w -= 1;
            } else if dst_h > 1 {
                dst_h -= 1;
            } else {
                break;
            }
        }
    }
    Ok((dst_w, dst_h))
}

/// Returns the extra output buffer bytes allocated concurrently with the
/// source buffers when downscaling, or `0` when the dimensions match.
pub(super) fn downscale_output_bytes(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    channels: usize,
    has_alpha: bool,
) -> Option<usize> {
    if src_w == dst_w && src_h == dst_h {
        return Some(0);
    }
    let bpp = channels.checked_add(usize::from(has_alpha))?;
    (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|pixels| pixels.checked_mul(bpp))
}

/// Box-averages a decoded image buffer to `(dst_w, dst_h)` when smaller.
///
/// When an alpha plane is present, color channels are premultiplied by alpha
/// before averaging and un-premultiplied afterward so transparent pixels do not
/// tint visible edges.
pub(super) fn downscale_buffers(
    src_w: u32,
    src_h: u32,
    channels: usize,
    color: Vec<u8>,
    alpha: Option<Vec<u8>>,
    dst_w: u32,
    dst_h: u32,
) -> (Vec<u8>, Option<Vec<u8>>) {
    if src_w == dst_w && src_h == dst_h {
        return (color, alpha);
    }
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let mut out_color = vec![0u8; dw * dh * channels];
    let mut out_alpha = alpha.as_ref().map(|_| vec![0u8; dw * dh]);
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = ((dy + 1) * sh / dh).max(y0 + 1).min(sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = ((dx + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut sum = [0u64; 3];
            let mut sum_a = 0u64;
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = sy * sw;
                for sx in x0..x1 {
                    let idx = (row + sx) * channels;
                    if let Some(a) = &alpha {
                        let av = u64::from(a.get(row + sx).copied().unwrap_or(255));
                        sum_a += av;
                        for (c, slot) in sum.iter_mut().take(channels).enumerate() {
                            *slot += u64::from(color.get(idx + c).copied().unwrap_or(0)) * av;
                        }
                    } else {
                        for (c, slot) in sum.iter_mut().take(channels).enumerate() {
                            *slot += u64::from(color.get(idx + c).copied().unwrap_or(0));
                        }
                    }
                    count += 1;
                }
            }
            let out_idx = (dy * dw + dx) * channels;
            if let Some(oa) = out_alpha.as_mut() {
                oa[dy * dw + dx] = ((sum_a + count / 2) / count.max(1)) as u8;
                for (c, &s) in sum.iter().take(channels).enumerate() {
                    out_color[out_idx + c] = (s + sum_a / 2).checked_div(sum_a).unwrap_or(0) as u8;
                }
            } else {
                for (c, &s) in sum.iter().take(channels).enumerate() {
                    out_color[out_idx + c] = ((s + count / 2) / count.max(1)) as u8;
                }
            }
        }
    }
    (out_color, out_alpha)
}

/// Collects converted rows and scales them down with a box filter as they
/// arrive. It gives the same result as [`downscale_buffers`], with premultiplied colour when there is alpha.
pub(super) struct RowScaler {
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    channels: usize,
    color: Vec<u8>,
    alpha: Option<Vec<u8>>,
    /// The destination column of each source column, when scaling.
    columns: Vec<usize>,
    /// The number of source columns of each destination column.
    widths: Vec<u64>,
    sums: Vec<u64>,
    alpha_sums: Vec<u64>,
    /// Source rows read, and source rows in the sums.
    row: usize,
    rows_in_sums: u64,
    out_row: usize,
}

impl RowScaler {
    pub(super) fn new(
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        channels: usize,
        has_alpha: bool,
    ) -> Self {
        let (sw, sh, dw, dh) = (
            src_w as usize,
            src_h as usize,
            dst_w as usize,
            dst_h as usize,
        );
        let scaled = sw != dw || sh != dh;
        let mut columns = Vec::new();
        let mut widths = Vec::new();
        if scaled {
            columns = vec![0; sw];
            widths = vec![0; dw];
            for (dx, width) in widths.iter_mut().enumerate() {
                let x0 = dx * sw / dw;
                let x1 = ((dx + 1) * sw / dw).max(x0 + 1).min(sw);
                for slot in &mut columns[x0..x1] {
                    *slot = dx;
                }
                *width = (x1 - x0) as u64;
            }
        }
        RowScaler {
            src_h: sh,
            dst_w: dw,
            dst_h: dh,
            channels,
            color: vec![0; dw * dh * channels],
            alpha: has_alpha.then(|| vec![255; dw * dh]),
            sums: vec![0; if scaled { dw * channels } else { 0 }],
            alpha_sums: vec![0; if scaled && has_alpha { dw } else { 0 }],
            columns,
            widths,
            row: 0,
            rows_in_sums: 0,
            out_row: 0,
        }
    }

    fn scaled(&self) -> bool {
        !self.columns.is_empty() || self.src_h != self.dst_h
    }

    pub(super) fn bytes(&self) -> usize {
        self.color.len()
            + self.alpha.as_ref().map_or(0, Vec::len)
            + (self.sums.len() + self.alpha_sums.len() + self.widths.len()) * 8
            + self.columns.len() * 8
    }

    pub(super) fn push_row(&mut self, pixels: &[u8], alphas: Option<&[u8]>) {
        let channels = self.channels;
        if !self.scaled() {
            let start = self.row * self.dst_w * channels;
            if let Some(out) = self.color.get_mut(start..start + pixels.len()) {
                out.copy_from_slice(pixels);
            }
            if let (Some(out), Some(alphas)) = (self.alpha.as_mut(), alphas) {
                let start = self.row * self.dst_w;
                if let Some(out) = out.get_mut(start..start + alphas.len()) {
                    out.copy_from_slice(alphas);
                }
            }
            self.row += 1;
            return;
        }
        for (x, pixel) in pixels.chunks_exact(channels).enumerate() {
            let dx = self.columns[x];
            if let Some(alphas) = alphas {
                let a = u64::from(alphas[x]);
                self.alpha_sums[dx] += a;
                for (c, &value) in pixel.iter().enumerate() {
                    self.sums[dx * channels + c] += u64::from(value) * a;
                }
            } else {
                for (c, &value) in pixel.iter().enumerate() {
                    self.sums[dx * channels + c] += u64::from(value);
                }
            }
        }
        self.row += 1;
        self.rows_in_sums += 1;
        let dy = self.out_row;
        if dy < self.dst_h {
            let y1 = ((dy + 1) * self.src_h / self.dst_h).max(dy * self.src_h / self.dst_h + 1);
            if self.row >= y1.min(self.src_h) {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        let channels = self.channels;
        let dy = self.out_row;
        for dx in 0..self.dst_w {
            let count = (self.widths[dx] * self.rows_in_sums).max(1);
            let out = (dy * self.dst_w + dx) * channels;
            if let Some(alpha) = self.alpha.as_mut() {
                let sum_a = self.alpha_sums[dx];
                alpha[dy * self.dst_w + dx] = ((sum_a + count / 2) / count) as u8;
                for c in 0..channels {
                    let sum = self.sums[dx * channels + c];
                    self.color[out + c] = (sum + sum_a / 2).checked_div(sum_a).unwrap_or(0) as u8;
                }
                self.alpha_sums[dx] = 0;
            } else {
                for c in 0..channels {
                    let sum = self.sums[dx * channels + c];
                    self.color[out + c] = ((sum + count / 2) / count) as u8;
                }
            }
        }
        self.sums.fill(0);
        self.rows_in_sums = 0;
        self.out_row += 1;
    }

    /// Returns the colour samples and the alpha samples, if any pixel is
    /// not opaque.
    pub(super) fn finish(self) -> (Vec<u8>, Option<Vec<u8>>) {
        let alpha = self.alpha.filter(|alpha| alpha.iter().any(|&a| a != 255));
        (self.color, alpha)
    }
}
