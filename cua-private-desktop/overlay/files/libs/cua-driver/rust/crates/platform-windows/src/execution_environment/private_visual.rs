//! PrintWindow-only visual observer for the private-desktop lane.
//!
//! This intentionally does not fall back to WGC, desktop-region BitBlt, or
//! foreground capture. The private v1 contract is narrower: restored-visible
//! targets, same-desktop PrintWindow(PW_RENDERFULLCONTENT), a sentinel-filled
//! backing bitmap, and explicit trust/diff receipts.

use anyhow::{bail, Context, Result};
use std::thread;
use std::time::Duration;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetWindowDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RGBQUAD,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic, IsWindowVisible};

const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
const SENTINEL_BGRA: [u8; 4] = [255, 0, 255, 255];
const BASELINE_SETTLE_DELAY: Duration = Duration::from_millis(500);
const BASELINE_PAIR_DELAY: Duration = Duration::from_millis(250);
const BASELINE_RETRY_DELAY: Duration = Duration::from_millis(120);
const POST_MUTATION_DELAY: Duration = Duration::from_millis(350);
const POST_MUTATION_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_BASELINE_ATTEMPTS: usize = 6;
const MAX_POST_MUTATION_ATTEMPTS: usize = 8;
// Keep the relative noise envelope and the original absolute cap.
const BASELINE_NOISE_DIVISOR: u64 = 200; // 0.5% of all pixels.
const BASELINE_NOISE_MIN_SAMPLES: u64 = 16;
const BASELINE_NOISE_MAX_SAMPLES: u64 = 1_024;

#[derive(Clone, Debug)]
pub struct PrivateVisualFrame {
    pub pixels_bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub print_succeeded: bool,
    pub sentinel_count: u64,
    pub sampled_pixels: u64,
}

impl PrivateVisualFrame {
    pub fn trusted(&self) -> bool {
        self.print_succeeded && self.sentinel_count == 0
    }

    /// Verification consumes raw BGRA pixels. Convert only when an actual
    /// image is requested, so intermediate baseline/post frames never encode.
    /// Reuse the upstream raw-pixel resize/encode path without an intermediate
    /// PNG or an additional full-frame copy.
    pub fn into_captured_image(mut self) -> cua_driver_core::image_utils::CapturedImage {
        use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};
        for pixel in self.pixels_bgra.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        CapturedImage::Rgba(RgbaFrame {
            width: self.width,
            height: self.height,
            rgba: self.pixels_bgra,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrivateVisualDiff {
    pub changed_samples: u64,
    pub diff_sum: u64,
}

#[derive(Clone, Debug)]
pub struct PrivateVisualBaseline {
    pub frame: PrivateVisualFrame,
    pub attempts: usize,
    pub baseline_diff: PrivateVisualDiff,
    noise_mask: Vec<bool>,
}

impl PrivateVisualBaseline {
    pub fn noise_masked_samples(&self) -> u64 {
        self.noise_mask.iter().filter(|masked| **masked).count() as u64
    }
}

#[derive(Clone, Debug)]
pub struct PrivateVisualMutation {
    pub frame: PrivateVisualFrame,
    pub mutation_diff: PrivateVisualDiff,
    pub attempts: usize,
}

fn restored_visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

/// The receipt's historical sampled_pixels field now counts every pixel.
fn frame_pixel_capacity(width: u32, height: u32) -> Result<usize> {
    let capacity = (width as usize)
        .checked_mul(height as usize)
        .filter(|&count| count != 0)
        .context("invalid private visual frame dimensions")?;
    capacity
        .checked_mul(4)
        .context("private visual frame byte length overflow")?;
    Ok(capacity)
}

fn validate_frame_pixels(pixels: &[u8], width: u32, height: u32) -> Result<usize> {
    let capacity = frame_pixel_capacity(width, height)?;
    if pixels.len() != capacity * 4 {
        bail!("private visual pixel buffer does not match frame dimensions");
    }
    Ok(capacity)
}

fn sampled_sentinel_count(pixels: &[u8], width: u32, height: u32) -> Result<(u64, u64)> {
    let capacity = validate_frame_pixels(pixels, width, height)?;
    // Any pixel may now become evidence; no holes in the trust check.
    let sentinel = pixels
        .chunks_exact(4)
        .filter(|pixel| pixel[0] == 255 && pixel[1] == 0 && pixel[2] == 255)
        .count();
    Ok((sentinel as u64, capacity as u64))
}

pub fn baseline_noise_limit(sampled_pixels: u64) -> u64 {
    if sampled_pixels == 0 {
        return 0;
    }
    let proportional = sampled_pixels.div_ceil(BASELINE_NOISE_DIVISOR);
    proportional
        .max(BASELINE_NOISE_MIN_SAMPLES)
        .min(BASELINE_NOISE_MAX_SAMPLES)
        .min(sampled_pixels)
}

fn diff_frames_with_mask(
    a: &PrivateVisualFrame,
    b: &PrivateVisualFrame,
    ignored_samples: Option<&[bool]>,
    mut observed_changes: Option<&mut [bool]>,
) -> Result<PrivateVisualDiff> {
    if a.width != b.width || a.height != b.height {
        bail!(
            "private visual frame size changed: {}x{} -> {}x{}",
            a.width,
            a.height,
            b.width,
            b.height
        );
    }

    let capacity = validate_frame_pixels(&a.pixels_bgra, a.width, a.height)?;
    validate_frame_pixels(&b.pixels_bgra, b.width, b.height)?;
    if ignored_samples.is_some_and(|mask| mask.len() != capacity)
        || observed_changes
            .as_ref()
            .is_some_and(|mask| mask.len() != capacity)
    {
        bail!("private visual sample mask does not match frame dimensions");
    }

    // Contiguous equality is the fast path for stable frames.
    if a.pixels_bgra == b.pixels_bgra {
        return Ok(PrivateVisualDiff {
            changed_samples: 0,
            diff_sum: 0,
        });
    }

    let mut changed = 0u64;
    let mut sum = 0u64;
    // Compare contiguous blocks first, inspecting individual channels only
    // in blocks containing a real change. No sparse sampling or approximation.
    const BLOCK_BYTES: usize = 4096;
    for (block_index, (before_block, after_block)) in a
        .pixels_bgra
        .chunks(BLOCK_BYTES)
        .zip(b.pixels_bgra.chunks(BLOCK_BYTES))
        .enumerate()
    {
        if before_block == after_block {
            continue;
        }
        for (offset, (before, after)) in before_block
            .chunks_exact(4)
            .zip(after_block.chunks_exact(4))
            .enumerate()
        {
            if before == after {
                continue;
            }
            let index = block_index * (BLOCK_BYTES / 4) + offset;
            if let Some(mask) = observed_changes.as_deref_mut() {
                mask[index] = true;
            }
            if ignored_samples.is_some_and(|mask| mask[index]) {
                continue;
            }
            changed += 1;
            sum += before
                .iter()
                .zip(after)
                .map(|(a, b)| a.abs_diff(*b) as u64)
                .sum::<u64>();
        }
    }
    Ok(PrivateVisualDiff {
        changed_samples: changed,
        diff_sum: sum,
    })
}

pub fn diff_frames(a: &PrivateVisualFrame, b: &PrivateVisualFrame) -> Result<PrivateVisualDiff> {
    diff_frames_with_mask(a, b, None, None)
}

pub fn capture(hwnd_raw: u64) -> Result<PrivateVisualFrame> {
    let hwnd = HWND(hwnd_raw as *mut _);
    if !restored_visible(hwnd) {
        bail!("private visual observer requires a restored-visible target; hwnd=0x{hwnd_raw:x}");
    }

    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }
        .context("GetWindowRect failed for private visual observer")?;
    let width_i = rect.right - rect.left;
    let height_i = rect.bottom - rect.top;
    if width_i <= 0 || height_i <= 0 {
        bail!(
            "private visual observer got invalid window bounds {}x{}",
            width_i,
            height_i
        );
    }

    let width = width_i as u32;
    let height = height_i as u32;
    let byte_len = frame_pixel_capacity(width, height)? * 4;
    let image_size = u32::try_from(byte_len).context("private visual DIB exceeds u32 size")?;

    unsafe {
        let screen_dc = GetWindowDC(Some(hwnd));
        if screen_dc.0.is_null() {
            bail!("GetWindowDC returned null for private visual observer");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.0.is_null() {
            let _ = ReleaseDC(Some(hwnd), screen_dc);
            bail!("CreateCompatibleDC returned null for private visual observer");
        }

        // System.Drawing's Format32bppArgb Bitmap (used by the accepted B3
        // canary) is DIB-backed. Use the same kind of backing store rather
        // than a device-dependent compatible bitmap so PrintWindow writes
        // into directly readable 32-bit BGRA memory.
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width_i,
                biHeight: -height_i,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: image_size,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default(); 1],
        };
        let mut bits = std::ptr::null_mut();
        let bitmap =
            match CreateDIBSection(Some(screen_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                Ok(bitmap) => bitmap,
                Err(error) => {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(Some(hwnd), screen_dc);
                    return Err(error)
                        .context("CreateDIBSection failed for private visual observer");
                }
            };
        if bits.is_null() {
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(Some(hwnd), screen_dc);
            bail!("CreateDIBSection returned a null pixel pointer");
        }
        let old_bitmap = SelectObject(mem_dc, bitmap.into());

        let backing = std::slice::from_raw_parts_mut(bits as *mut u8, byte_len);
        for pixel in backing.chunks_exact_mut(4) {
            pixel.copy_from_slice(&SENTINEL_BGRA);
        }

        let print_succeeded = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT).as_bool();
        // Copy while the DIB section is still alive; deleting the HBITMAP
        // invalidates the backing pointer.
        let pixels = backing.to_vec();

        let _ = SelectObject(mem_dc, old_bitmap);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(Some(hwnd), screen_dc);

        let (sentinel_count, sampled_pixels) = sampled_sentinel_count(&pixels, width, height)?;

        Ok(PrivateVisualFrame {
            pixels_bgra: pixels,
            width,
            height,
            print_succeeded,
            sentinel_count,
            sampled_pixels,
        })
    }
}

pub fn capture_trusted(hwnd: u64) -> Result<PrivateVisualFrame> {
    let frame = capture(hwnd)?;
    if !frame.print_succeeded {
        bail!("PrintWindow(PW_RENDERFULLCONTENT) returned false for private visual observer");
    }
    if frame.sentinel_count != 0 {
        bail!(
            "private visual observer rejected sentinel-contaminated frame: {}/{} sampled pixels remain sentinel",
            frame.sentinel_count,
            frame.sampled_pixels
        );
    }
    Ok(frame)
}

pub fn settle_baseline(hwnd: u64) -> Result<PrivateVisualBaseline> {
    thread::sleep(BASELINE_SETTLE_DELAY);
    let first = capture_trusted(hwnd)?;
    let mut noise_mask = vec![false; frame_pixel_capacity(first.width, first.height)?];
    let mut reference = first;
    let mut max_diff_sum = 0u64;

    for attempt in 1..=MAX_BASELINE_ATTEMPTS {
        thread::sleep(BASELINE_PAIR_DELAY);
        let next = capture_trusted(hwnd)?;
        let pair_diff =
            diff_frames_with_mask(&reference, &next, None, Some(noise_mask.as_mut_slice()))?;
        max_diff_sum = max_diff_sum.max(pair_diff.diff_sum);
        if pair_diff.changed_samples == 0 {
            return Ok(PrivateVisualBaseline {
                frame: next,
                attempts: attempt,
                baseline_diff: PrivateVisualDiff {
                    changed_samples: noise_mask.iter().filter(|masked| **masked).count() as u64,
                    diff_sum: max_diff_sum,
                },
                noise_mask,
            });
        }
        reference = next;
        if attempt != MAX_BASELINE_ATTEMPTS {
            thread::sleep(BASELINE_RETRY_DELAY);
        }
    }

    let noise_samples = noise_mask.iter().filter(|masked| **masked).count() as u64;
    let noise_limit = baseline_noise_limit(reference.sampled_pixels);
    if noise_samples <= noise_limit {
        return Ok(PrivateVisualBaseline {
            frame: reference,
            attempts: MAX_BASELINE_ATTEMPTS,
            baseline_diff: PrivateVisualDiff {
                changed_samples: noise_samples,
                diff_sum: max_diff_sum,
            },
            noise_mask,
        });
    }

    bail!(
        "private visual baseline exceeded bounded noise envelope after {MAX_BASELINE_ATTEMPTS} attempts; masked_samples={noise_samples}, noise_limit={noise_limit}, max_pair_diff_sum={max_diff_sum}"
    )
}

pub fn capture_post_mutation(
    hwnd: u64,
    baseline: &PrivateVisualBaseline,
) -> Result<PrivateVisualMutation> {
    thread::sleep(POST_MUTATION_DELAY);
    for attempt in 1..=MAX_POST_MUTATION_ATTEMPTS {
        let frame = capture_trusted(hwnd)?;
        let mutation_diff =
            diff_frames_with_mask(&baseline.frame, &frame, Some(&baseline.noise_mask), None)?;
        if mutation_diff.changed_samples != 0 || attempt == MAX_POST_MUTATION_ATTEMPTS {
            return Ok(PrivateVisualMutation {
                frame,
                mutation_diff,
                attempts: attempt,
            });
        }
        thread::sleep(POST_MUTATION_RETRY_DELAY);
    }
    unreachable!("post-mutation capture loop must return")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampled_sentinel_detects_magenta() {
        let pixels = vec![0, 0, 0, 0, 255, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (sentinel, sampled) = sampled_sentinel_count(&pixels, 2, 2).unwrap();
        assert_eq!(sampled, 4);
        assert_eq!(sentinel, 1);
    }

    #[test]
    fn diff_counts_changed_sampled_pixels() {
        let base = PrivateVisualFrame {
            pixels_bgra: vec![0; 4 * 4 * 4],
            width: 4,
            height: 4,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 16,
        };
        let mut changed = base.clone();
        changed.pixels_bgra[0] = 10;
        let diff = diff_frames(&base, &changed).unwrap();
        assert_eq!(diff.changed_samples, 1);
        assert_eq!(diff.diff_sum, 10);
    }

    #[test]
    fn every_pixel_including_previous_grid_holes_is_mutation_evidence() {
        let base = PrivateVisualFrame {
            pixels_bgra: vec![0; 5 * 3 * 4],
            width: 5,
            height: 3,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 15,
        };
        for index in 0..15 {
            let mut changed = base.clone();
            changed.pixels_bgra[index * 4 + 1] = 23;
            let diff = diff_frames(&base, &changed).unwrap();
            assert_eq!(diff.changed_samples, 1, "pixel index={index}");
            assert_eq!(diff.diff_sum, 23);
        }
    }

    #[test]
    fn changed_pixels_across_block_boundary_and_tail_are_counted() {
        let base = PrivateVisualFrame {
            pixels_bgra: vec![0; 1025 * 4],
            width: 1025,
            height: 1,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 1025,
        };
        let mut changed = base.clone();
        changed.pixels_bgra[1023 * 4] = 7;
        changed.pixels_bgra[1024 * 4 + 3] = 19;
        let mut observed = vec![false; 1025];
        let diff = diff_frames_with_mask(&base, &changed, None, Some(&mut observed)).unwrap();
        assert_eq!(diff.changed_samples, 2);
        assert_eq!(diff.diff_sum, 26);
        assert_eq!(observed.iter().filter(|&&v| v).count(), 2);
        assert!(observed[1023] && observed[1024]);
        observed[1024] = false;
        let diff = diff_frames_with_mask(&base, &changed, Some(&observed), None).unwrap();
        assert_eq!(diff.changed_samples, 1);
        assert_eq!(diff.diff_sum, 19);
    }

    #[test]
    fn malformed_frame_is_not_a_trusted_partial_comparison() {
        let base = PrivateVisualFrame {
            pixels_bgra: vec![0; 2 * 2 * 4],
            width: 2,
            height: 2,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 4,
        };
        let mut truncated = base.clone();
        truncated.pixels_bgra.pop();
        assert!(diff_frames(&base, &truncated).is_err());
        assert!(sampled_sentinel_count(&truncated.pixels_bgra, 2, 2).is_err());
    }

    #[test]
    fn noise_mask_is_exact_per_pixel_not_a_coarse_grid_cell() {
        let base = PrivateVisualFrame {
            pixels_bgra: vec![0; 2 * 2 * 4],
            width: 2,
            height: 2,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 4,
        };
        let mut changed = base.clone();
        changed.pixels_bgra[0] = 9;
        changed.pixels_bgra[4] = 21;
        let mut observed = [false; 4];
        diff_frames_with_mask(&base, &changed, None, Some(&mut observed)).unwrap();
        assert_eq!(observed, [true, true, false, false]);
        let diff = diff_frames_with_mask(&base, &changed, Some(&[true, false, false, false]), None)
            .unwrap();
        assert_eq!(diff.changed_samples, 1);
        assert_eq!(diff.diff_sum, 21);
    }

    #[test]
    fn raw_frame_encoding_matches_legacy_png_and_resize() {
        use cua_driver_core::image_utils::{
            encode_bgra_to_png, resize_png_if_needed, ScreenshotEncoding,
        };

        let frame = PrivateVisualFrame {
            pixels_bgra: (0..8 * 6 * 4).map(|i| (i * 37 % 256) as u8).collect(),
            width: 8,
            height: 6,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 48,
        };
        let legacy = encode_bgra_to_png(&frame.pixels_bgra, frame.width, frame.height).unwrap();
        for max_dim in [0, 1, 4, 8, 16] {
            let expected = resize_png_if_needed(&legacy, max_dim).unwrap();
            let (actual, width, height) = frame
                .clone()
                .into_captured_image()
                .encode(max_dim, ScreenshotEncoding::Png)
                .unwrap();
            assert_eq!(actual, expected, "max_dim={max_dim}");
            assert_eq!(
                (width, height),
                cua_driver_core::image_utils::png_dimensions(&expected).unwrap()
            );
        }
    }

    #[test]
    fn bounded_baseline_noise_is_small_and_capped() {
        assert_eq!(baseline_noise_limit(0), 0);
        assert_eq!(baseline_noise_limit(4), 4);
        assert_eq!(baseline_noise_limit(57_600), 288);
        assert_eq!(baseline_noise_limit(1_000_000), 1_024);
    }

    #[test]
    fn masked_baseline_noise_does_not_become_mutation_evidence() {
        let base = PrivateVisualFrame {
            pixels_bgra: vec![0; 4 * 4 * 4],
            width: 4,
            height: 4,
            print_succeeded: true,
            sentinel_count: 0,
            sampled_pixels: 16,
        };
        let mut changed = base.clone();
        changed.pixels_bgra[0] = 10;
        changed.pixels_bgra[8] = 20;
        let mut mask = [false; 16];
        mask[0] = true;
        let diff = diff_frames_with_mask(&base, &changed, Some(&mask), None).unwrap();
        assert_eq!(diff.changed_samples, 1);
        assert_eq!(diff.diff_sum, 20);
    }
}
