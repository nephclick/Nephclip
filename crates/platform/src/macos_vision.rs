//! macOS Apple Vision offline subject & object segmentation on Apple Neural Engine.
//!
//! Uses `VNGenerateForegroundInstanceMaskRequest` (macOS 14+ subject/object lift) and
//! `VNGeneratePersonSegmentationRequest` (macOS 12+ person matte) directly via Objective-C
//! runtime messaging (`objc2`) and `CVPixelBuffer`, with zero external processes or network
//! downloads. Returns a closed normalized contour polygon `Vec<(f64, f64)>` in `[0.0, 1.0]`.
//!
//! If Vision is unavailable or finds no foreground instance at the clicked point, this returns
//! `Err(...)` and the caller transparently falls back to NephClip's pure-Rust contour engine.

#![cfg(target_os = "macos")]
#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2::msg_send;
use objc2::rc::autoreleasepool;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2_core_foundation::CFRetained;
use objc2_core_video::{
    CVImageBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};

#[link(name = "Vision", kind = "framework")]
unsafe extern "C" {}

const BGRA_8: u32 = u32::from_be_bytes(*b"BGRA");
const CONTOUR_RAYS: usize = 28;

/// Segment a subject or object from an RGBA8 frame using Apple Vision on the Neural Engine.
///
/// - `x`, `y`: normalized coordinates in `[0.0, 1.0]` (origin top-left).
/// - `mode`: `"person"` for person segmentation, anything else (`"object"` / `"auto"`) for
///   foreground instance lift (falling back to person segmentation on older macOS).
pub fn segment_subject(width: u32, height: u32, rgba: &[u8], x: f64, y: f64, mode: &str) -> Result<(Vec<(f64, f64)>, String), String> {
    if width == 0 || height == 0 {
        return Err("empty frame".into());
    }
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if rgba.len() < expected {
        return Err("frame buffer too small".into());
    }
    let pb = create_bgra_buffer(width, height, rgba)?;
    autoreleasepool(|_| run_vision_request(&pb, x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), mode))
}

fn create_bgra_buffer(width: u32, height: u32, rgba: &[u8]) -> Result<CFRetained<CVImageBuffer>, String> {
    let mut raw: *mut CVImageBuffer = ptr::null_mut();
    // SAFETY: `CVPixelBufferCreate` writes a +1 retained buffer into `raw` on status 0.
    let status = unsafe { CVPixelBufferCreate(None, width as usize, height as usize, BGRA_8, None, NonNull::from(&mut raw)) };
    let raw = NonNull::new(raw).filter(|_| status == 0).ok_or_else(|| format!("CVPixelBufferCreate failed ({status})"))?;
    // SAFETY: `raw` is a newly created +1 retained `CVPixelBuffer`.
    let pb = unsafe { CFRetained::from_raw(raw) };

    // SAFETY: Locking the buffer before accessing its base address.
    let lock_status = unsafe { CVPixelBufferLockBaseAddress(&pb, CVPixelBufferLockFlags(0)) };
    if lock_status != 0 {
        return Err(format!("CVPixelBufferLockBaseAddress failed ({lock_status})"));
    }
    copy_rgba_to_bgra(&pb, width as usize, height as usize, rgba);
    // SAFETY: Matching unlock for the lock above.
    unsafe { CVPixelBufferUnlockBaseAddress(&pb, CVPixelBufferLockFlags(0)) };
    Ok(pb)
}

fn copy_rgba_to_bgra(pb: &CVImageBuffer, width: usize, height: usize, rgba: &[u8]) {
    let base = CVPixelBufferGetBaseAddress(pb) as *mut u8;
    let bpr = CVPixelBufferGetBytesPerRow(pb);
    if base.is_null() || bpr < width.saturating_mul(4) {
        return;
    }
    for row in 0..height {
        let src_off = row.saturating_mul(width).saturating_mul(4);
        let dst_off = row.saturating_mul(bpr);
        for col in 0..width {
            let s = src_off + col * 4;
            let d = dst_off + col * 4;
            if s + 3 >= rgba.len() {
                break;
            }
            // SAFETY: `d + 3 < height * bpr` within the locked CVPixelBuffer allocation.
            unsafe {
                *base.add(d) = rgba[s + 2];
                *base.add(d + 1) = rgba[s + 1];
                *base.add(d + 2) = rgba[s];
                *base.add(d + 3) = rgba[s + 3];
            }
        }
    }
}

fn run_vision_request(pb: &CVImageBuffer, nx: f64, ny: f64, mode: &str) -> Result<(Vec<(f64, f64)>, String), String> {
    let handler_cls = AnyClass::get(c"VNImageRequestHandler").ok_or_else(|| "Vision.framework unavailable".to_string())?;
    let dict_cls = AnyClass::get(c"NSDictionary").ok_or_else(|| "NSDictionary unavailable".to_string())?;
    let pb_ptr: *const c_void = (pb as *const CVImageBuffer).cast();

    // SAFETY: Standard ObjC alloc/initWithCVPixelBuffer:options: on VNImageRequestHandler with an empty NSDictionary.
    let handler: *mut AnyObject = unsafe {
        let opts: *mut AnyObject = msg_send![dict_cls, dictionary];
        let alloc: *mut AnyObject = msg_send![handler_cls, alloc];
        msg_send![alloc, initWithCVPixelBuffer: pb_ptr, options: opts]
    };
    if handler.is_null() {
        return Err("failed to create VNImageRequestHandler".into());
    }

    let result = if mode.eq_ignore_ascii_case("person") {
        run_person_segmentation(handler)
    } else {
        run_foreground_instance(handler, nx, ny).or_else(|_| run_person_segmentation(handler))
    };

    // SAFETY: Release the +1 owned handler allocated above.
    unsafe {
        let _: () = msg_send![handler, release];
    }
    result
}

fn run_foreground_instance(handler: *mut AnyObject, nx: f64, ny: f64) -> Result<(Vec<(f64, f64)>, String), String> {
    let req_cls =
        AnyClass::get(c"VNGenerateForegroundInstanceMaskRequest").ok_or_else(|| "VNGenerateForegroundInstanceMaskRequest requires macOS 14+".to_string())?;
    // SAFETY: Standard ObjC alloc/init on VNGenerateForegroundInstanceMaskRequest.
    let req: *mut AnyObject = unsafe {
        let alloc: *mut AnyObject = msg_send![req_cls, alloc];
        msg_send![alloc, init]
    };
    if req.is_null() {
        return Err("failed to create foreground instance request".into());
    }

    let out = perform_and_extract_instance(handler, req, nx, ny);
    // SAFETY: Release the +1 owned request.
    unsafe {
        let _: () = msg_send![req, release];
    }
    out
}

fn perform_and_extract_instance(handler: *mut AnyObject, req: *mut AnyObject, nx: f64, ny: f64) -> Result<(Vec<(f64, f64)>, String), String> {
    perform_request(handler, req)?;
    // SAFETY: `results` returns an autoreleased NSArray<VNObservation*>* (or nil).
    let results: *mut AnyObject = unsafe { msg_send![req, results] };
    let obs = first_object(results).ok_or_else(|| "Apple Vision found no foreground subject".to_string())?;
    // SAFETY: `instanceMask` returns a non-owning CVPixelBufferRef (OneComponent8 instance map).
    let mask_pb: *const CVImageBuffer = unsafe { msg_send![obs, instanceMask] };
    if mask_pb.is_null() {
        return Err("Apple Vision returned empty instance mask".into());
    }
    let (mw, mh, bytes) = read_one_component_buffer(mask_pb)?;
    let target_id = pick_instance_id(mw, mh, &bytes, nx, ny).ok_or_else(|| "no foreground instance detected".to_string())?;
    let binary: Vec<bool> = bytes.iter().map(|&v| v == target_id).collect();
    let pts = extract_contour_from_mask(mw, mh, &binary)?;
    Ok((pts, "Apple Vision (Neural Engine)".into()))
}

fn run_person_segmentation(handler: *mut AnyObject) -> Result<(Vec<(f64, f64)>, String), String> {
    let req_cls = AnyClass::get(c"VNGeneratePersonSegmentationRequest").ok_or_else(|| "VNGeneratePersonSegmentationRequest unavailable".to_string())?;
    // SAFETY: Standard ObjC alloc/init on VNGeneratePersonSegmentationRequest.
    let req: *mut AnyObject = unsafe {
        let alloc: *mut AnyObject = msg_send![req_cls, alloc];
        msg_send![alloc, init]
    };
    if req.is_null() {
        return Err("failed to create person segmentation request".into());
    }
    // qualityLevel = 1 (Balanced: crisp edges at ~25ms on Apple Silicon).
    // SAFETY: `setQualityLevel:` takes NSUInteger (usize).
    unsafe {
        let _: () = msg_send![req, setQualityLevel: 1usize];
    }

    let out = perform_and_extract_person(handler, req);
    // SAFETY: Release the +1 owned request.
    unsafe {
        let _: () = msg_send![req, release];
    }
    out
}

fn perform_and_extract_person(handler: *mut AnyObject, req: *mut AnyObject) -> Result<(Vec<(f64, f64)>, String), String> {
    perform_request(handler, req)?;
    // SAFETY: `results` returns an autoreleased NSArray<VNPixelBufferObservation*>* (or nil).
    let results: *mut AnyObject = unsafe { msg_send![req, results] };
    let obs = first_object(results).ok_or_else(|| "Apple Vision found no person in frame".to_string())?;
    // SAFETY: `pixelBuffer` returns a non-owning CVPixelBufferRef (OneComponent8 matte).
    let mask_pb: *const CVImageBuffer = unsafe { msg_send![obs, pixelBuffer] };
    if mask_pb.is_null() {
        return Err("Apple Vision returned empty person matte".into());
    }
    let (mw, mh, bytes) = read_one_component_buffer(mask_pb)?;
    let binary: Vec<bool> = bytes.iter().map(|&v| v >= 128).collect();
    let pts = extract_contour_from_mask(mw, mh, &binary)?;
    Ok((pts, "Apple Vision (Person Matte)".into()))
}

fn perform_request(handler: *mut AnyObject, req: *mut AnyObject) -> Result<(), String> {
    let arr_cls = AnyClass::get(c"NSArray").ok_or_else(|| "NSArray unavailable".to_string())?;
    let mut err: *mut AnyObject = ptr::null_mut();
    // SAFETY: `arrayWithObject:` creates an autoreleased 1-element NSArray; `performRequests:error:` runs synchronously.
    let ok: Bool = unsafe {
        let arr: *mut AnyObject = msg_send![arr_cls, arrayWithObject: req];
        msg_send![handler, performRequests: arr, error: &mut err]
    };
    if ok.as_bool() { Ok(()) } else { Err("Apple Vision performRequests failed".into()) }
}

fn first_object(array: *mut AnyObject) -> Option<*mut AnyObject> {
    if array.is_null() {
        return None;
    }
    // SAFETY: `firstObject` returns nil if empty, otherwise a valid autoreleased object pointer.
    let obj: *mut AnyObject = unsafe { msg_send![array, firstObject] };
    if obj.is_null() { None } else { Some(obj) }
}

fn read_one_component_buffer(pb_ptr: *const CVImageBuffer) -> Result<(usize, usize, Vec<u8>), String> {
    // SAFETY: Caller verified `pb_ptr` is non-null and valid for the duration of the autoreleasepool.
    let pb = unsafe { &*pb_ptr };
    // SAFETY: Read-only lock on the Vision output pixel buffer.
    let status = unsafe { CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
    if status != 0 {
        return Err(format!("failed to lock Vision mask buffer ({status})"));
    }
    let w = CVPixelBufferGetWidth(pb);
    let h = CVPixelBufferGetHeight(pb);
    let bpr = CVPixelBufferGetBytesPerRow(pb);
    let base = CVPixelBufferGetBaseAddress(pb) as *const u8;
    let mut out = vec![0u8; w.saturating_mul(h)];
    if !base.is_null() && bpr >= w {
        for row in 0..h {
            // SAFETY: Row lies within `h * bpr` bytes of the locked buffer.
            let src = unsafe { std::slice::from_raw_parts(base.add(row.saturating_mul(bpr)), w) };
            let dst_off = row.saturating_mul(w);
            if let Some(dst) = out.get_mut(dst_off..dst_off + w) {
                dst.copy_from_slice(src);
            }
        }
    }
    // SAFETY: Matching unlock for the read-only lock above.
    unsafe { CVPixelBufferUnlockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) };
    if w == 0 || h == 0 {
        return Err("empty Vision mask dimensions".into());
    }
    Ok((w, h, out))
}

fn pick_instance_id(w: usize, h: usize, bytes: &[u8], nx: f64, ny: f64) -> Option<u8> {
    let cx = ((nx * w as f64).round() as isize).clamp(0, w.saturating_sub(1) as isize);
    let cy = ((ny * h as f64).round() as isize).clamp(0, h.saturating_sub(1) as isize);
    // Search expanding rings around the clicked point first so clicking near an edge still hits.
    for radius in 0..=16isize {
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx.abs() != radius && dy.abs() != radius {
                    continue;
                }
                let px = cx + dx;
                let py = cy + dy;
                if px >= 0 && px < w as isize && py >= 0 && py < h as isize {
                    let v = bytes.get(py as usize * w + px as usize).copied().unwrap_or(0);
                    if v != 0 {
                        return Some(v);
                    }
                }
            }
        }
    }
    // Otherwise pick the largest foreground instance in the frame.
    let mut counts = [0usize; 256];
    for &v in bytes {
        if v != 0 {
            counts[v as usize] += 1;
        }
    }
    counts.iter().enumerate().skip(1).max_by_key(|&(_, &c)| c).filter(|&(_, &c)| c > 0).map(|(id, _)| id as u8)
}

fn extract_contour_from_mask(w: usize, h: usize, mask: &[bool]) -> Result<Vec<(f64, f64)>, String> {
    let mut sum_x = 0.0f64;
    let mut sum_y = 0.0f64;
    let mut count = 0usize;
    for y in 0..h {
        for x in 0..w {
            if mask.get(y * w + x).copied().unwrap_or(false) {
                sum_x += x as f64;
                sum_y += y as f64;
                count += 1;
            }
        }
    }
    if count < 16 {
        return Err("segmented region too small".into());
    }
    let cx = sum_x / count as f64;
    let cy = sum_y / count as f64;
    let mut radii = [0.0f64; CONTOUR_RAYS];
    let inv_step = CONTOUR_RAYS as f64 / std::f64::consts::TAU;
    for y in 0..h {
        for x in 0..w {
            if !mask.get(y * w + x).copied().unwrap_or(false) {
                continue;
            }
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let mut angle = dy.atan2(dx);
            if angle < 0.0 {
                angle += std::f64::consts::TAU;
            }
            let bin = ((angle * inv_step).floor() as usize) % CONTOUR_RAYS;
            let dist = dx.hypot(dy);
            if dist > radii[bin] {
                radii[bin] = dist;
            }
        }
    }
    // Fill any empty ray from its neighbours and apply 1 gentle smoothing pass.
    let mean_r = radii.iter().copied().filter(|&r| r > 0.0).sum::<f64>() / radii.iter().filter(|&&r| r > 0.0).count().max(1) as f64;
    for r in &mut radii {
        if *r <= 0.0 {
            *r = mean_r;
        }
    }
    let mut smooth = [0.0f64; CONTOUR_RAYS];
    for i in 0..CONTOUR_RAYS {
        let prev = radii[(i + CONTOUR_RAYS - 1) % CONTOUR_RAYS];
        let next = radii[(i + 1) % CONTOUR_RAYS];
        smooth[i] = 0.2 * prev + 0.6 * radii[i] + 0.2 * next;
    }
    let wf = w.max(1) as f64;
    let hf = h.max(1) as f64;
    let mut pts = Vec::with_capacity(CONTOUR_RAYS);
    for (i, &r) in smooth.iter().enumerate() {
        let angle = (i as f64 + 0.5) * (std::f64::consts::TAU / CONTOUR_RAYS as f64);
        let px = ((cx + r * angle.cos()) / wf).clamp(0.0, 1.0);
        let py = ((cy + r * angle.sin()) / hf).clamp(0.0, 1.0);
        pts.push((px, py));
    }
    Ok(pts)
}
