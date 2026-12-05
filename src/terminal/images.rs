//! Client-side kitty-graphics image store (issue #213).
//!
//! The daemon lifts image transmissions out of the PTY byte stream and forwards
//! them out-of-band as compact frames (`DaemonMsg::Image` / `DaemonMsg::DeleteImage`
//! — see [`tty7_core::core::kitty_graphics`]). This module is the client end: it
//! decodes each frame into a GPUI [`RenderImage`], anchors it to the grid cell the
//! cursor sat on when the command arrived, and hands the placed images to the
//! paint path so the element can blit them over the character grid.
//!
//! # Why anchor by absolute row
//!
//! An image's position has to survive scrolling. A kitty image is placed at the
//! cursor cell as it stood when its command appeared in the stream; once recorded,
//! the grid keeps scrolling under it. We store the row as an absolute index from
//! the top of scrollback (`history_size - display_offset + cursor_line`) and
//! convert back to a screen row at paint time (`anchor_row - history_size +
//! display_offset`, the inverse conversion). Below the scrollback limit — where a
//! pane spends most of its life — this is exact; past it the anchor drifts by the
//! (unobservable) discard count, and a browser that redraws every frame corrects
//! it on the next transmit anyway.
//!
//! Images and uploads are stored separately for the primary and alternate grids.
//!
//! # Uploads and placements
//!
//! Kitty splits an image from where it appears: an upload is pixels under an
//! `i=` id, a *placement* says which part of them to draw and where. The store
//! models both, because a sender that owns its viewport repaints that way — it
//! deletes every placement, redraws its text, then places the same image again
//! (an `a=p` command carrying geometry and no pixels at all). Keeping the
//! uploads is what makes that repaint cost tens of bytes instead of a re-sent
//! frame, and it is why the lowercase delete selectors (`a`, `i`, `p`) keep the
//! pixels while the uppercase ones (`A`, `I`, `P`) free them.
//!
//! GPUI's sprite atlas expects **BGRA** pixels (it swaps R↔B when caching an
//! `image` crate `RgbaImage` — see `gpui::img`), so [`decode`] does the swap once
//! at ingest; the placed [`RenderImage`] is uploaded verbatim thereafter.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use gpui::{Pixels, Point, RenderImage, Size, point, px, size};
use image::{Frame, RgbaImage};
use smallvec::SmallVec;

use tty7_core::core::kitty_graphics::{Image, ImageDelete, Placement, WireFormat};

/// One image placed on the grid, ready to blit.
#[derive(Clone)]
pub struct PlacedImage {
    /// Decoded pixels as a GPUI render image (BGRA, one frame).
    pub data: Arc<RenderImage>,
    /// Row index from the top of scrollback at placement time — the position
    /// anchor. See the module docs for when it stops being exact.
    pub anchor_row: i64,
    /// Column of the top-left cell.
    pub anchor_col: usize,
    /// Source pixel dimensions, for deriving the cell span when the sender did
    /// not give an explicit one.
    pub width_px: u32,
    pub height_px: u32,
    /// Explicit cell span the sender requested (`c=` / `r=`); 0 means "derive
    /// from the pixel size and the cell size at paint time".
    pub cols: u32,
    pub rows: u32,
    /// The rectangle of the source image this placement shows, in image pixels:
    /// `x`, `y`, `w`, `h`. A zero width or height means "to the edge". A sender
    /// that scrolls a tall image crops it this way rather than drawing past the
    /// row it anchored at, so the crop is part of the placement, not a redraw of
    /// the pixels.
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    /// Sub-cell offset of the placement's top-left, in device pixels (`X`/`Y`).
    pub cell_x: i32,
    pub cell_y: i32,
    /// `z=` — stacking order; higher paints on top.
    pub z_index: i32,
    /// The kitty image id (`i=`) and placement id (`p=`), for targeted deletes.
    /// `id == 0` is an anonymous image, removable only by a delete-all.
    pub id: u32,
    pub placement: u32,
    /// Unique per placement instance within a store, so the paint path can tell
    /// its snapshot apart from a replacement even when both reference the same
    /// decoded pixels (which shared data now makes common).
    pub key: u64,
    /// Set immediately before the paint path hands this frame to GPUI. Frames
    /// replaced before their first paint have no atlas allocation to evict and
    /// can release their pixel buffer immediately.
    pub painted: Arc<AtomicBool>,
}

impl PlacedImage {
    /// Where to blit the *whole* image so that the source region this placement
    /// asks for — `x=`/`y=`/`w=`/`h=`, a zero extent meaning "to the edge", as
    /// the spec puts it — exactly fills `band`, the cell rectangle in logical
    /// pixels. The point is returned relative to the band's origin; the caller
    /// clips the blit to the band.
    ///
    /// Mapping the rectangle instead of re-cutting the bitmap is what keeps a
    /// scroll cheap: the sender's crop costs no second texture and no second
    /// decode, only a different scale and a negative offset. With no crop this
    /// reduces to the image scaled to fill the band on both axes.
    ///
    /// The origin is settled before the extent, because an omitted `w=`/`h=`
    /// means the rest of the image *from that origin*, not the whole image:
    /// defaulting it to the full size would put the origin outside the region
    /// and clamp it away, quietly drawing from the top-left instead.
    pub fn source_blit(&self, band: Size<Pixels>) -> (Point<Pixels>, Size<Pixels>) {
        let src_x = self.src_x.min(self.width_px);
        let src_y = self.src_y.min(self.height_px);
        // `decode` refuses a zero-sized image, so these are floors on a
        // degenerate *region*, and the divides below are safe.
        let src_w = if self.src_w == 0 {
            self.width_px - src_x
        } else {
            self.src_w.min(self.width_px - src_x)
        }
        .max(1);
        let src_h = if self.src_h == 0 {
            self.height_px - src_y
        } else {
            self.src_h.min(self.height_px - src_y)
        }
        .max(1);
        let band_w: f32 = band.width.into();
        let band_h: f32 = band.height.into();
        let per_x = band_w / src_w as f32;
        let per_y = band_h / src_h as f32;
        (
            point(px(-(src_x as f32 * per_x)), px(-(src_y as f32 * per_y))),
            size(
                px(self.width_px as f32 * per_x),
                px(self.height_px as f32 * per_y),
            ),
        )
    }
}

/// One decoded image the store can place again — the pixel half of kitty's
/// model, as distinct from the placements drawn from it.
///
/// Keeping it is what lets an `a=p` placement cost tens of bytes: a sender that
/// uploads once and re-places on every repaint (pi's fullscreen mode, most TUIs
/// that own their viewport) never has to re-send a frame tty7 has already
/// decoded.
struct StoredImage {
    render: Arc<RenderImage>,
    width_px: u32,
    height_px: u32,
    painted: Arc<AtomicBool>,
    /// Decoded size, for the byte budget below.
    bytes: usize,
}

/// A pane's decoded uploads, their placements, and the retired render images
/// awaiting atlas eviction — shared between the reader thread (writer) and the
/// paint path (reader).
///
/// `retired` is the other half of the fix for a browser that repaints at 60fps:
/// each transmitted frame becomes a fresh [`RenderImage`] with a new atlas id,
/// so the *previous* frame's GPU tile has to be dropped or the sprite atlas
/// grows without bound (see [`take_retired`](ImageStore::take_retired)). The
/// reader can't touch the atlas — that needs `&mut Window` — so it parks the
/// superseded `Arc`s here and the paint path drains and drops them.
#[derive(Default)]
struct StoreInner {
    /// Decoded pixels by image id (`i=`). Anonymous images (`i` unset) can't be
    /// re-placed and so are never stored here, only placed.
    data: HashMap<u32, StoredImage>,
    /// Ids in upload order, oldest first — the eviction order for `data`.
    order: VecDeque<u32>,
    data_bytes: usize,
    placed: Vec<PlacedImage>,
    next_key: u64,
    retired: Vec<Arc<RenderImage>>,
}

/// A pane's placed images, shared between the reader thread (writer) and the
/// paint path (reader).
#[derive(Clone, Default)]
pub struct ImageStore {
    primary: Arc<Mutex<StoreInner>>,
    alternate: Arc<Mutex<StoreInner>>,
    alt: bool,
}

/// Cap on placed images retained at once. A browser deletes-then-transmits every
/// frame, so the live set is tiny; this only bounds a sender that transmits
/// without ever deleting, dropping the oldest rather than growing without limit.
const MAX_IMAGES: usize = 256;

/// Cap on decoded images held for re-placement, mirroring [`MAX_IMAGES`]: one
/// entry per image that can still be placed, and an image with a placement
/// alive belongs in here or its placements could never be re-drawn.
const MAX_STORED_IMAGES: usize = MAX_IMAGES;

/// Cap on the decoded bytes held for re-placement. Bounds what
/// [`MAX_STORED_IMAGES`] can't: 256 4K frames would be ~8 GB, and a sender is
/// told nothing when the store trims — kitty drops its oldest images under a
/// memory budget too, and the sender recovers the same way here: by
/// re-transmitting when it finds an id it needs is gone.
const MAX_STORED_BYTES: usize = 64 << 20;

impl ImageStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return a handle permanently bound to the selected grid.
    pub fn for_screen(&self, alt: bool) -> Self {
        Self {
            primary: self.primary.clone(),
            alternate: self.alternate.clone(),
            alt,
        }
    }

    fn inner(&self) -> &Mutex<StoreInner> {
        if self.alt {
            &self.alternate
        } else {
            &self.primary
        }
    }

    /// Clear this screen; use the worker's `clear_screen` when decoding.
    pub fn clear_screen(&self) {
        if let Ok(mut inner) = self.inner().lock() {
            inner.drop_placements(|_| true);
            inner.drop_all_data();
        }
    }

    /// Decode a snapshot frame on the reader thread, preserving every upload
    /// and its order with subsequent placements and live operations.
    pub fn apply_snapshot_image(&self, mut frame: PendingFrame) -> bool {
        let Some((data, width_px, height_px)) = decode(&mut frame.img) else {
            return false;
        };
        let img = &frame.img;
        let placed = PlacedImage {
            data,
            anchor_row: frame.anchor_row,
            anchor_col: frame.anchor_col,
            width_px,
            height_px,
            cols: img.cols,
            rows: img.rows,
            src_x: img.src_x,
            src_y: img.src_y,
            src_w: img.src_w,
            src_h: img.src_h,
            cell_x: img.cell_x,
            cell_y: img.cell_y,
            z_index: img.z_index,
            id: img.id,
            placement: img.placement,
            key: 0,
            painted: Arc::new(AtomicBool::new(false)),
        };
        if img.transmit_only {
            self.file(placed);
        } else {
            self.place(placed);
        }
        true
    }

    /// Place a freshly received image at (`anchor_row`, `anchor_col`), filing
    /// its pixels under `i=` so a later `a=p` can place them again. A new
    /// transmission with the same id replaces the pixels *and* every placement
    /// drawn from them (kitty reuses an id to update an image); otherwise the
    /// placement is appended. A named image larger than the stored byte budget
    /// is rejected after removing any older upload with the same id. Anything
    /// superseded is retired for atlas eviction.
    pub fn place(&self, img: PlacedImage) {
        let Ok(mut inner) = self.inner().lock() else {
            return;
        };
        if !inner.store_data(&img) {
            return;
        }
        // A transmission places the image at the cursor it arrived on; a
        // placement already on screen under the same `i=`/`p=` is the thing
        // being redrawn, not a second copy.
        inner.push_placement(img, true);
    }

    /// File an upload's pixels without drawing them. This is what a
    /// placement-only delete leaves behind: the sender still expects the image to
    /// exist — its next repaint places it with `a=p` — but the picture it put up
    /// is gone. Anonymous images can never be re-placed, so there is nothing to
    /// file for those.
    pub fn file(&self, img: PlacedImage) {
        let Ok(mut inner) = self.inner().lock() else {
            return;
        };
        inner.store_data(&img);
    }
    /// Place an image transmitted earlier, from an `a=p` command.
    ///
    /// Returns whether a placement was drawn. An id the store no longer holds —
    /// an upload from before this client attached, or one dropped by the budget
    /// — is refused, and the sender recovers the only way it can: by
    /// re-transmitting. Nothing about that is fatal, so it stays quiet.
    ///
    /// A placement with no `p=` is a *new* placement, as kitty says: one image can
    /// be on screen twice, and a sender that repaints deletes its old placements
    /// first (`d=a` — exactly what pi does). A `p=` naming a placement that is
    /// already there replaces that one.
    pub fn place_at(&self, placement: &Placement, anchor_row: i64, anchor_col: usize) -> bool {
        let Ok(mut inner) = self.inner().lock() else {
            return false;
        };
        let Some(stored) = inner.data.get(&placement.id) else {
            return false;
        };
        let img = PlacedImage {
            data: stored.render.clone(),
            anchor_row,
            anchor_col,
            width_px: stored.width_px,
            height_px: stored.height_px,
            cols: placement.cols,
            rows: placement.rows,
            src_x: placement.src_x,
            src_y: placement.src_y,
            src_w: placement.src_w,
            src_h: placement.src_h,
            cell_x: placement.cell_x,
            cell_y: placement.cell_y,
            z_index: placement.z_index,
            id: placement.id,
            placement: placement.placement,
            key: 0,
            painted: stored.painted.clone(),
        };
        // A named placement is a position the sender can target again (`d=p`),
        // so it replaces itself; an unnamed one is simply added.
        let replace = placement.placement != 0;
        inner.push_placement(img, replace);
        true
    }

    /// Apply a delete selector.
    ///
    /// Case matters here, and collapsing it was a bug: lowercase `a` removes
    /// the visible placements but *keeps* the uploaded pixels, which is how a
    /// sender that owns its viewport repaints — delete every placement, rewrite
    /// the text, place again. Uppercase `A` frees the pixels too. The same
    /// distinction runs through `i`/`I` and `p`/`P`.
    ///
    /// Selectors tty7 doesn't model (by cell, by z-index, by number) leave the
    /// store untouched rather than guessing.
    pub fn delete(&self, del: &ImageDelete) {
        let Ok(mut inner) = self.inner().lock() else {
            return;
        };
        match del.target {
            b'a' => {
                inner.drop_placements(|_| true);
            }
            b'A' => {
                inner.drop_placements(|_| true);
                inner.drop_all_data();
            }
            b'i' => {
                inner.drop_placements(|p| p.id == del.id);
            }
            b'I' => {
                inner.drop_placements(|p| p.id == del.id);
                inner.drop_data(del.id);
            }
            b'p' | b'P' => {
                // Scoped to its image when an id is given, across images when not.
                let matched: Vec<u32> = inner
                    .placed
                    .iter()
                    .filter(|p| p.placement == del.placement && (del.id == 0 || p.id == del.id))
                    .map(|p| p.id)
                    .collect();
                inner.drop_placements(|p| {
                    p.placement == del.placement && (del.id == 0 || p.id == del.id)
                });
                if del.target == b'P' {
                    for id in matched {
                        inner.drop_data(id);
                    }
                }
            }
            // A selector we don't model: leave the store untouched.
            _ => {}
        }
    }

    /// Snapshot the placed images for a paint pass, lowest `z=` first so the
    /// stack that reaches the scene matches what the sender asked for. Cheap:
    /// the live set is small and `PlacedImage` is a handful of fields plus an
    /// `Arc` clone.
    pub fn snapshot(&self) -> Vec<PlacedImage> {
        let Ok(inner) = self.inner().lock() else {
            return Vec::new();
        };
        let mut placed = inner.placed.clone();
        // Stable, so placements with the same `z` keep arrival order.
        placed.sort_by_key(|p| p.z_index);
        placed
    }

    /// Claim one still-current placement immediately before painting it.
    ///
    /// The store lock closes the race with replacement: once this returns true,
    /// a replacing frame must retire the old atlas image. If the snapshot is
    /// already stale, it is not painted and needs no later atlas cleanup.
    ///
    /// The claim is keyed on the placement's own identity, not on its pixels:
    /// placements of one image share the decoded buffer, so a pointer compare
    /// would let a stale snapshot of the *old* placement claim the new one.
    pub fn claim_for_paint(&self, image: &PlacedImage) -> bool {
        self.inner()
            .lock()
            .map(|inner| {
                let current = inner.placed.iter().any(|placed| placed.key == image.key);
                if current {
                    image.painted.store(true, Ordering::Release);
                }
                current
            })
            .unwrap_or(false)
    }

    /// Take the render images retired since the last call, for the paint path to
    /// evict from the sprite atlas (`Window::drop_image`). Draining here — the
    /// one place with `&mut Window` — is what stops a 60fps re-transmitting
    /// sender from leaking a GPU tile per frame and dragging the compositor down.
    pub fn take_retired(&self) -> Vec<Arc<RenderImage>> {
        [&self.primary, &self.alternate]
            .into_iter()
            .flat_map(|store| {
                store
                    .lock()
                    .map(|mut s| std::mem::take(&mut s.retired))
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Drain every image that may have an atlas allocation when its pane is
    /// released. The caller must stop the decode worker first so no new frame
    /// can land after this drain.
    pub fn take_for_release(&self) -> Vec<Arc<RenderImage>> {
        [&self.primary, &self.alternate]
            .into_iter()
            .flat_map(|store| {
                store
                    .lock()
                    .map(|mut inner| {
                        let mut images = std::mem::take(&mut inner.retired);
                        // Every filed image, plus any anonymous placement (which never
                        // gets filed — it can't be re-placed).
                        for (_, stored) in inner.data.drain() {
                            if stored.painted.load(Ordering::Acquire) {
                                images.push(stored.render);
                            }
                        }
                        inner.order.clear();
                        inner.data_bytes = 0;
                        for placed in inner.placed.drain(..) {
                            if placed.id == 0 && placed.painted.load(Ordering::Acquire) {
                                images.push(placed.data);
                            }
                        }
                        images
                    })
                    .unwrap_or_default()
            })
            .collect()
    }

    /// Drop everything (the grid was cleared, so every anchor is meaningless).
    /// The uploaded pixels go with the placements — a `RIS` wipes kitty's store
    /// too, and keeping them would leave atlas tiles alive with nothing able to
    /// place them. Retired frames are evicted as usual.
    pub fn clear(&self) {
        self.for_screen(false).clear_screen();
        self.for_screen(true).clear_screen();
    }
}

impl StoreInner {
    /// File decoded pixels under their id, superseding an earlier upload of the
    /// same id (and, with it, every placement drawn from those older pixels).
    /// Anonymous images can't be re-placed, so they are not filed at all.
    /// Returns false if a named image exceeds the byte budget.
    fn store_data(&mut self, img: &PlacedImage) -> bool {
        if img.id == 0 {
            return true;
        }
        self.drop_data(img.id);
        let bytes = (img.width_px as usize)
            .saturating_mul(img.height_px as usize)
            .saturating_mul(4);
        // Reject before evicting other uploads: this image could never fit, and
        // adding a placement without filed pixels would leave it untracked.
        if bytes > MAX_STORED_BYTES {
            return false;
        }
        self.order.push_back(img.id);
        self.data_bytes = self.data_bytes.saturating_add(bytes);
        self.data.insert(
            img.id,
            StoredImage {
                render: img.data.clone(),
                width_px: img.width_px,
                height_px: img.height_px,
                painted: img.painted.clone(),
                bytes,
            },
        );
        self.enforce_budget();
        true
    }

    /// Replace-or-append a placement, then hold the live set to its cap.
    /// `key` is stamped here, so a placement's identity is unique even when two
    /// of them share an image and a `p=`.
    ///
    /// Never retires pixels: a placement of a filed image borrows them, and only
    /// [`drop_data`](Self::drop_data) may decide they are gone — retiring here
    /// would evict a texture that is about to be drawn again, once per repaint.
    /// An anonymous placement (`i=` unset) owns its pixels, so dropping one is a
    /// retirement.
    /// Append a placement, or replace the one it names, then hold the live set to
    /// its cap. `key` is stamped here, so a placement's identity is unique even
    /// when two of them share an image and a `p=`.
    ///
    /// Never retires pixels: a placement of a filed image borrows them, and only
    /// [`drop_data`](Self::drop_data) may decide they are gone — retiring here
    /// would evict a texture that is about to be drawn again, once per repaint.
    /// An anonymous placement (`i=` unset) owns its pixels, so dropping one is a
    /// retirement.
    fn push_placement(&mut self, mut img: PlacedImage, replace_existing: bool) {
        // Same (id, placement) is the placement being redrawn — but only when the
        // caller says so: an `a=p` with no `p=` adds another copy. An anonymous
        // image (id 0) never matches, so each anonymous transmit is distinct.
        // Matching on `key` is what makes the old snapshot unpaintable.
        if replace_existing && img.id != 0 {
            self.placed
                .retain(|p| !(p.id == img.id && p.placement == img.placement));
        }
        if img.key == 0 {
            self.next_key += 1;
            img.key = self.next_key;
        }
        self.placed.push(img);
        let overflow = self.placed.len().saturating_sub(MAX_IMAGES);
        if overflow > 0 {
            let retired = &mut self.retired;
            for p in self.placed.drain(..overflow) {
                if p.id == 0 && p.painted.load(Ordering::Acquire) {
                    retired.push(p.data);
                }
            }
        }
    }

    /// Remove every placement `pred` accepts; returns the image ids that lost
    /// one. Removing a filed placement does not retire its pixels — they may
    /// still be placed again, which is the point of the `a`/`i`/`p` selectors.
    /// An anonymous placement owns its pixels, so it is retired here.
    fn drop_placements(&mut self, pred: impl Fn(&PlacedImage) -> bool) -> Vec<u32> {
        let mut removed = Vec::new();
        let retired = &mut self.retired;
        self.placed.retain(|p| {
            let hit = pred(p);
            if hit {
                if p.id == 0 && p.painted.load(Ordering::Acquire) {
                    retired.push(p.data.clone());
                }
                if p.id != 0 {
                    removed.push(p.id);
                }
            }
            !hit
        });
        removed
    }

    /// Forget one uploaded image, retiring its atlas tile and any placement that
    /// was drawing it.
    fn drop_data(&mut self, id: u32) {
        let Some(stored) = self.data.remove(&id) else {
            return;
        };
        self.order.retain(|&queued| queued != id);
        self.data_bytes = self.data_bytes.saturating_sub(stored.bytes);
        if stored.painted.load(Ordering::Acquire) {
            self.retired.push(stored.render);
        }
        self.placed.retain(|p| p.id != id);
    }

    fn drop_all_data(&mut self) {
        let ids: Vec<u32> = self.data.keys().copied().collect();
        for id in ids {
            self.drop_data(id);
        }
    }

    /// Evict the oldest uploads until the store fits its count and byte budgets.
    fn enforce_budget(&mut self) {
        while self.data.len() > MAX_STORED_IMAGES || self.data_bytes > MAX_STORED_BYTES {
            let Some(oldest) = self.order.front().copied() else {
                break;
            };
            self.drop_data(oldest);
        }
    }
}

/// A raw (still-compressed) image frame handed to the [`DecodeWorker`], with the
/// grid anchor the reader captured the instant the transmission arrived. Keeping
/// the anchor with the frame lets decoding move off the reader thread without
/// losing the cursor position the image was drawn at.
pub struct PendingFrame {
    pub img: Image,
    pub anchor_row: i64,
    pub anchor_col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameIdentity {
    id: u32,
    placement: u32,
}

impl FrameIdentity {
    fn of(img: &Image) -> Self {
        Self {
            id: img.id,
            placement: img.placement,
        }
    }

    fn deleted_by(self, del: &ImageDelete) -> bool {
        match del.target {
            b'a' | b'A' => true,
            b'i' | b'I' => self.id == del.id,
            b'p' | b'P' => self.placement == del.placement && (del.id == 0 || self.id == del.id),
            _ => false,
        }
    }
}

struct QueuedFrame {
    frame: PendingFrame,
    identity: FrameIdentity,
    replaceable: bool,
    sequence: u64,
    /// Whether this transmission still gets to *place* itself. A placement-only
    /// delete (`d=a`, `d=i`, `d=p`) that arrives while this frame is queued or
    /// decoding removes the placement the sender just made, but not the image:
    /// in stream order the delete came second, so the pixels are filed and the
    /// placement is dropped. Cancelling the whole frame instead — the obvious
    /// reading — loses the upload the sender expects to place again with `a=p`,
    /// and dropping the delete instead leaves an image on screen that the sender
    /// has just deleted, sitting there over whatever it paints next.
    places: bool,
}

#[derive(Clone, Copy)]
struct InFlight {
    sequence: u64,
    identity: FrameIdentity,
    /// Whether this frame still gets to place once it finishes decoding. See
    /// [`QueuedFrame::places`] — the same question, asked of the frame the
    /// worker is holding rather than one still in the queue.
    places: bool,
}

#[derive(Default)]
struct InboxState {
    pending: VecDeque<QueuedFrame>,
    pending_bytes: usize,
    latest: Vec<(FrameIdentity, u64)>,
    in_flight: Option<InFlight>,
    cancelled_in_flight: Option<u64>,
    /// Placements waiting for a particular upload to finish decoding.
    deferred: Vec<(u64, Placement, i64, usize)>,
    next_sequence: u64,
    closed: bool,
}

struct DecodeInbox {
    state: Mutex<InboxState>,
    ready: Condvar,
}

const MAX_PENDING_FRAMES: usize = 4;
const MAX_PENDING_BYTES: usize = tty7_core::core::kitty_graphics::MAX_IMAGE_BYTES;

impl DecodeInbox {
    fn new() -> Self {
        Self {
            state: Mutex::new(InboxState::default()),
            ready: Condvar::new(),
        }
    }

    fn submit(&self, frame: PendingFrame) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.closed {
            return;
        }

        state.next_sequence = state.next_sequence.wrapping_add(1);
        let sequence = state.next_sequence;
        let identity = FrameIdentity::of(&frame.img);
        let replaceable = frame.img.id != 0;
        if replaceable {
            if let Some(index) = state
                .pending
                .iter()
                .position(|queued| queued.replaceable && queued.identity == identity)
                && let Some(old) = state.pending.remove(index)
            {
                state.pending_bytes = state.pending_bytes.saturating_sub(old.frame.img.data.len());
                state.deferred.retain(|(seq, _, _, _)| *seq != old.sequence);
            }
            if let Some((_, latest)) = state
                .latest
                .iter_mut()
                .find(|(candidate, _)| *candidate == identity)
            {
                *latest = sequence;
            } else {
                state.latest.push((identity, sequence));
            }
        }

        state.pending_bytes = state.pending_bytes.saturating_add(frame.img.data.len());
        let places = !frame.img.transmit_only;
        state.pending.push_back(QueuedFrame {
            frame,
            identity,
            replaceable,
            sequence,
            places,
        });
        while state.pending.len() > MAX_PENDING_FRAMES
            || (state.pending.len() > 1 && state.pending_bytes > MAX_PENDING_BYTES)
        {
            if let Some(old) = state.pending.pop_front() {
                state.pending_bytes = state.pending_bytes.saturating_sub(old.frame.img.data.len());
                state.deferred.retain(|(seq, _, _, _)| *seq != old.sequence);
                remove_latest_if(
                    &mut state.latest,
                    old.replaceable.then_some(old.identity),
                    old.sequence,
                );
            }
        }
        drop(state);
        self.ready.notify_one();
    }

    fn delete(&self, del: &ImageDelete, store: &ImageStore) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        // Two different things a delete does to an image: free its data, or
        // remove only the placements drawn from it. Uppercase selectors free the
        // data, so work queued towards that upload is dropped outright.
        // Lowercase ones (`d=a`, `d=i`, `d=p`) keep the data — and a sender that
        // owns its viewport deletes its placements on every repaint, expecting
        // the upload to still be there for the `a=p` that follows — so a frame
        // still queued or still decoding has to finish and be filed. But it must
        // no longer *place*: in stream order the delete came second, and an image
        // the sender just deleted that keeps painting would sit there over
        // whatever the sender draws in its place.
        let freed_ids: Vec<u32> = if del.target == b'P' {
            state
                .deferred
                .iter()
                .filter_map(|(_, placement, _, _)| {
                    FrameIdentity {
                        id: placement.id,
                        placement: placement.placement,
                    }
                    .deleted_by(del)
                    .then_some(placement.id)
                })
                .collect()
        } else {
            Vec::new()
        };
        state.deferred.retain(|(_, placement, _, _)| {
            !FrameIdentity {
                id: placement.id,
                placement: placement.placement,
            }
            .deleted_by(del)
                && !freed_ids.contains(&placement.id)
        });
        let matches =
            |identity: FrameIdentity| identity.deleted_by(del) || freed_ids.contains(&identity.id);
        let frees_data = matches!(del.target, b'A' | b'I' | b'P');
        if frees_data {
            state.latest.retain(|(identity, _)| !matches(*identity));
        }
        if let Some(in_flight) = state.in_flight
            && matches(in_flight.identity)
        {
            if frees_data {
                state.cancelled_in_flight = Some(in_flight.sequence);
                state
                    .deferred
                    .retain(|(seq, _, _, _)| *seq != in_flight.sequence);
            } else {
                state.in_flight = Some(InFlight {
                    places: false,
                    ..in_flight
                });
            }
        }
        let mut kept = VecDeque::with_capacity(state.pending.len());
        while let Some(mut queued) = state.pending.pop_front() {
            if matches(queued.identity) {
                if frees_data {
                    state.pending_bytes = state
                        .pending_bytes
                        .saturating_sub(queued.frame.img.data.len());
                    state
                        .deferred
                        .retain(|(seq, _, _, _)| *seq != queued.sequence);
                    remove_latest_if(
                        &mut state.latest,
                        queued.replaceable.then_some(queued.identity),
                        queued.sequence,
                    );
                    continue;
                }
                queued.places = false;
            }
            kept.push_back(queued);
        }
        state.pending = kept;
        store.delete(del);
        for id in freed_ids {
            store.delete(&ImageDelete {
                target: b'I',
                id,
                placement: 0,
            });
        }
    }

    fn place(
        &self,
        placement: &Placement,
        anchor_row: i64,
        anchor_col: usize,
        store: &ImageStore,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if placement.id == 0 {
            return false;
        }
        let sequence = state
            .pending
            .iter()
            .rev()
            .find(|queued| queued.identity.id == placement.id)
            .map(|queued| queued.sequence)
            .or_else(|| {
                state
                    .in_flight
                    .filter(|flight| {
                        flight.identity.id == placement.id
                            && state.cancelled_in_flight != Some(flight.sequence)
                    })
                    .map(|flight| flight.sequence)
            });
        if let Some(sequence) = sequence {
            if placement.placement != 0 {
                state.deferred.retain(|(seq, p, _, _)| {
                    *seq != sequence || p.placement != placement.placement
                });
            }
            if state.deferred.len() >= MAX_IMAGES {
                state.deferred.remove(0);
            }
            state
                .deferred
                .push((sequence, *placement, anchor_row, anchor_col));
            true
        } else {
            store.place_at(placement, anchor_row, anchor_col)
        }
    }

    fn recv(&self) -> Option<QueuedFrame> {
        let mut state = self.state.lock().ok()?;
        while state.pending.is_empty() && !state.closed {
            state = self.ready.wait(state).ok()?;
        }
        let queued = state.pending.pop_front()?;
        state.pending_bytes = state
            .pending_bytes
            .saturating_sub(queued.frame.img.data.len());
        state.in_flight = Some(InFlight {
            sequence: queued.sequence,
            identity: queued.identity,
            places: queued.places,
        });
        Some(queued)
    }

    fn place_if_current(
        &self,
        queued: QueuedFrame,
        decoded: (Arc<RenderImage>, u32, u32),
        store: &ImageStore,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        // The frame this call is finishing, as the inbox last saw it: a
        // placement-only delete that arrived mid-decode is recorded there, not on
        // the `queued` value, which left the queue before the delete happened.
        let places = state
            .in_flight
            .filter(|in_flight| in_flight.sequence == queued.sequence)
            .is_none_or(|in_flight| in_flight.places)
            && queued.places;
        state.in_flight = None;
        let mut deferred = Vec::new();
        state.deferred.retain(|(sequence, placement, row, col)| {
            if *sequence == queued.sequence {
                deferred.push((*placement, *row, *col));
                false
            } else {
                true
            }
        });
        if state.cancelled_in_flight == Some(queued.sequence) {
            state.cancelled_in_flight = None;
            remove_latest_if(
                &mut state.latest,
                queued.replaceable.then_some(queued.identity),
                queued.sequence,
            );
            return false;
        }
        if queued.replaceable
            && !state.latest.iter().any(|(identity, sequence)| {
                *identity == queued.identity && *sequence == queued.sequence
            })
        {
            return false;
        }

        remove_latest_if(
            &mut state.latest,
            queued.replaceable.then_some(queued.identity),
            queued.sequence,
        );
        let (data, width_px, height_px) = decoded;
        let placed = PlacedImage {
            data,
            anchor_row: queued.frame.anchor_row,
            anchor_col: queued.frame.anchor_col,
            width_px,
            height_px,
            cols: queued.frame.img.cols,
            rows: queued.frame.img.rows,
            src_x: queued.frame.img.src_x,
            src_y: queued.frame.img.src_y,
            src_w: queued.frame.img.src_w,
            src_h: queued.frame.img.src_h,
            cell_x: queued.frame.img.cell_x,
            cell_y: queued.frame.img.cell_y,
            z_index: queued.frame.img.z_index,
            id: queued.frame.img.id,
            placement: queued.frame.img.placement,
            key: 0,
            painted: Arc::new(AtomicBool::new(false)),
        };
        if places {
            store.place(placed);
        } else {
            store.file(placed);
        }
        let mut changed = places;
        for (placement, row, col) in deferred {
            changed |= store.place_at(&placement, row, col);
        }
        changed
    }

    fn discard(&self, queued: QueuedFrame) {
        if let Ok(mut state) = self.state.lock() {
            state.in_flight = None;
            state
                .deferred
                .retain(|(seq, _, _, _)| *seq != queued.sequence);
            if state.cancelled_in_flight == Some(queued.sequence) {
                state.cancelled_in_flight = None;
            }
            remove_latest_if(
                &mut state.latest,
                queued.replaceable.then_some(queued.identity),
                queued.sequence,
            );
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
        }
        self.ready.notify_one();
    }

    #[cfg(test)]
    fn pending_frames(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.pending.len())
            .unwrap_or(0)
    }
}

fn remove_latest_if(
    latest: &mut Vec<(FrameIdentity, u64)>,
    key: Option<FrameIdentity>,
    sequence: u64,
) {
    if let Some(key) = key {
        latest.retain(|(candidate, current)| *candidate != key || *current != sequence);
    }
}

/// Off-thread image decoder with newest-frame-wins coalescing — the crux of the
/// performance story (issue #213).
///
/// A full-window browser frame is ~28 MB of RGBA after zlib inflate, and the
/// inflate alone measures ~42 ms. Doing that inline on the reader thread (which
/// also services PTY output and scrolling) blocks the whole pane for ~42 ms per
/// frame, and a 60fps sender queues frames faster than they drain — latency
/// grows without bound and scrolling stutters. This is the cost the
/// device-pixel resolution bump quadrupled.
///
/// The fix mirrors how kitty/ghostty stay smooth: decode off the I/O thread, and
/// when the producer outruns the decoder, **drop stale frames instead of
/// queuing them**. A bounded [`inbox`] of one *replaceable slot per image id*
/// means a re-transmitting browser only ever has its latest frame per image
/// waiting; older undecoded frames are discarded before they cost an inflate.
/// The worker decodes the newest, `place`s it, and wakes the view.
///
/// [`inbox`]: DecodeWorker::inbox
pub struct DecodeWorker {
    inbox: Arc<DecodeInbox>,
    store: ImageStore,
    handle: Option<JoinHandle<()>>,
}

impl DecodeWorker {
    /// Spawn the decode thread. `store` is the shared placement store the worker
    /// writes decoded frames into; `wake` is called after each successful decode
    /// so the view repaints (a cloned `EventProxy::send_event(Wakeup)` in
    /// practice). The thread ends after the returned worker closes and drains
    /// its bounded inbox.
    /// `store` is bound to a screen with `ImageStore::for_screen` before
    /// spawning. Use one worker per screen to isolate pending operations too.
    pub fn spawn(store: ImageStore, wake: impl Fn() + Send + 'static) -> Self {
        Self::spawn_with_decoder(store, wake, decode)
    }

    fn spawn_with_decoder(
        store: ImageStore,
        wake: impl Fn() + Send + 'static,
        decoder: impl Fn(&mut Image) -> Option<(Arc<RenderImage>, u32, u32)> + Send + 'static,
    ) -> Self {
        let inbox = Arc::new(DecodeInbox::new());
        let worker_inbox = inbox.clone();
        let worker_store = store.clone();
        let handle = std::thread::Builder::new()
            .name("tty7-image-decode".to_string())
            .spawn(move || Self::run(worker_inbox, worker_store, wake, decoder))
            .ok();
        Self {
            inbox,
            store,
            handle,
        }
    }

    /// Hand a raw frame to the worker. Never blocks the caller (the reader
    /// thread): the frame is queued and decoded asynchronously. If the worker
    /// has gone away the frame is silently dropped — the pane is tearing down.
    pub fn submit(&self, frame: PendingFrame) {
        self.inbox.submit(frame);
    }

    /// Clear this worker's screen, including queued and decoding uploads.
    /// Call when entering a fresh alternate screen.
    pub fn clear_screen(&self) {
        self.delete(&ImageDelete {
            target: b'A',
            id: 0,
            placement: 0,
        });
    }

    pub fn delete(&self, del: &ImageDelete) {
        self.inbox.delete(del, &self.store);
    }

    /// Apply a placement immediately or defer it until its pending upload lands.
    /// Returns whether it was placed or accepted for deferred placement.
    pub fn place(&self, placement: &Placement, anchor_row: i64, anchor_col: usize) -> bool {
        self.inbox
            .place(placement, anchor_row, anchor_col, &self.store)
    }

    /// The decode loop blocks for the next already-coalesced frame. Replacement
    /// happens synchronously in `submit`, before a large payload can accumulate
    /// behind a slow inflate.
    fn run(
        inbox: Arc<DecodeInbox>,
        store: ImageStore,
        wake: impl Fn(),
        decoder: impl Fn(&mut Image) -> Option<(Arc<RenderImage>, u32, u32)>,
    ) {
        while let Some(mut queued) = inbox.recv() {
            match decoder(&mut queued.frame.img) {
                Some(decoded) => {
                    if inbox.place_if_current(queued, decoded, &store) {
                        wake();
                    }
                }
                None => inbox.discard(queued),
            }
        }
    }

    #[cfg(test)]
    fn pending_frames(&self) -> usize {
        self.inbox.pending_frames()
    }
}

impl Drop for DecodeWorker {
    fn drop(&mut self) {
        self.inbox.close();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Decode a daemon [`Image`] frame into GPUI-ready pixels: inflate + expand to
/// RGBA (via the protocol type's own [`Image::to_rgba8`]), or decode a PNG
/// payload, then swap R↔B to the BGRA the sprite atlas wants. Returns the render
/// image and its true pixel dimensions (a PNG carries its own, overriding any
/// `s=`/`v=` the sender may have omitted). `None` if the payload can't be decoded.
///
/// Takes the [`Image`] by `&mut` so the uncompressed path can *move* its pixel
/// buffer straight into the render image (via [`Image::take_rgba8`]) rather than
/// cloning ~26 MiB per frame — the client hot path for a re-transmitting browser.
/// Only the pixel buffer is consumed; the image's placement metadata is left
/// intact for the caller.
pub fn decode(img: &mut Image) -> Option<(Arc<RenderImage>, u32, u32)> {
    let (src_w, src_h) = (img.width, img.height);
    let (mut rgba, w, h) = match img.format {
        WireFormat::Png => {
            // The one path pixels stay encoded through: decode with the `image`
            // crate (a direct dep, same version gpui uses) rather than the
            // protocol type, which declines PNG on purpose.
            let dyn_img = image::load_from_memory(&img.data).ok()?;
            let buf = dyn_img.into_rgba8();
            let (w, h) = buf.dimensions();
            (buf.into_raw(), w, h)
        }
        WireFormat::Rgb | WireFormat::Rgba => {
            let rgba = img.take_rgba8()?;
            (rgba, src_w, src_h)
        }
    };
    if w == 0 || h == 0 || rgba.len() < (w as usize * h as usize * 4) {
        return None;
    }
    rgba.truncate(w as usize * h as usize * 4);
    // RGBA → BGRA for the atlas. A channel swap and nothing else: `RenderImage`
    // holds *straight* alpha, not premultiplied. gpui's own producers say so —
    // `swap_rgba_pa_to_bgra`, which both the CoreGraphics text rasterizer and
    // the SVG renderer run their premultiplied output through, divides the
    // color channels back out by alpha on the way in. Premultiplying here would
    // darken every translucent pixel of an `f=100` PNG twice over.
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let buffer = RgbaImage::from_raw(w, h, rgba)?;
    let render = RenderImage::new(SmallVec::from_elem(Frame::new(buffer), 1));
    Some((Arc::new(render), w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A raw 1x1 opaque-red RGBA image, the minimum a placement needs, built the
    /// way the daemon delivers one (base64-decoded, uncompressed).
    fn red_pixel() -> Image {
        Image {
            width: 1,
            height: 1,
            data: vec![0xff, 0x00, 0x00, 0xff],
            compressed: false,
            ..Image::default()
        }
    }

    fn placed(id: u32, placement: u32) -> PlacedImage {
        let (data, w, h) = decode(&mut red_pixel()).unwrap();
        PlacedImage {
            data,
            anchor_row: 0,
            anchor_col: 0,
            width_px: w,
            height_px: h,
            cols: 0,
            rows: 0,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            cell_x: 0,
            cell_y: 0,
            z_index: 0,
            id,
            placement,
            key: 0,
            painted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// An `a=p` placement of `image` at `cols`×`rows` cells.
    fn placement(image: u32, placement: u32, cols: u32, rows: u32) -> Placement {
        Placement {
            id: image,
            placement,
            cols,
            rows,
            src_x: 0,
            src_y: 0,
            src_w: 0,
            src_h: 0,
            cell_x: 0,
            cell_y: 0,
            z_index: 0,
        }
    }

    /// A placement with the given source size and crop rectangle. `source_blit`
    /// reads only the numbers, so the pixels can be the cheapest available.
    fn region(width_px: u32, height_px: u32, src: (u32, u32, u32, u32)) -> PlacedImage {
        let mut img = red_pixel();
        let (data, _, _) = decode(&mut img).unwrap();
        PlacedImage {
            data,
            anchor_row: 0,
            anchor_col: 0,
            width_px,
            height_px,
            cols: 0,
            rows: 0,
            src_x: src.0,
            src_y: src.1,
            src_w: src.2,
            src_h: src.3,
            cell_x: 0,
            cell_y: 0,
            z_index: 0,
            id: 1,
            placement: 0,
            key: 0,
            painted: Arc::new(AtomicBool::new(false)),
        }
    }

    fn f(p: Pixels) -> f32 {
        p.into()
    }

    #[test]
    fn an_uncropped_placement_fills_the_band() {
        let band = size(px(1080.), px(1092.));
        let (offset, blit) = region(256, 256, (0, 0, 0, 0)).source_blit(band);
        assert_eq!(
            (f(offset.x), f(offset.y)),
            (0., 0.),
            "nothing to offset back"
        );
        assert_eq!((f(blit.width), f(blit.height)), (1080., 1092.));
    }

    /// A scrolled image is cropped by `y=`/`h=` with `r=` shortened to match, so
    /// the two axes must keep scaling by the same factor — otherwise every
    /// scrolled picture is quietly squashed.
    #[test]
    fn a_scrolled_crop_keeps_the_aspect() {
        // pi's own numbers for a 256px image at 60 cols, 26 rows, scrolled so
        // rows 12..20 show in 8 rows. Logical cells of 9x21 at scale 2.
        let band = size(px(540.), px(168.));
        let (offset, blit) = region(256, 256, (0, 118, 0, 79)).source_blit(band);
        let per_x = f(blit.width) / 256.;
        let per_y = f(blit.height) / 256.;
        assert!(
            (per_x / per_y - 1.).abs() < 0.02,
            "axes drifted apart: {per_x} vs {per_y}"
        );
        assert_eq!(f(blit.width), 540., "the band is still filled across");
        assert!(
            f(offset.y) < 0. && f(offset.y) > -f(blit.height),
            "the source must be pushed up by the hidden rows, got {}",
            f(offset.y)
        );
    }

    /// An omitted `w=` is the rest of the image *from `x=`*, not the whole image.
    /// Defaulting it to the full size used to put the origin outside the region
    /// and clamp it away, so a horizontal scroll drew from the left edge.
    #[test]
    fn an_omitted_extent_is_the_rest_of_the_image_from_the_origin() {
        let band = size(px(312.), px(312.));
        let (offset, blit) = region(256, 256, (100, 0, 0, 0)).source_blit(band);
        // 156 source pixels fill 312 band pixels: one source pixel is two.
        assert_eq!((f(offset.x), f(blit.width)), (-200., 512.));
        // And the same crop with `w=` given explicitly agrees with the default.
        assert_eq!(
            region(256, 256, (100, 0, 156, 256)).source_blit(band),
            (offset, blit),
            "the spec's default is the explicit form"
        );
    }

    #[test]
    fn a_region_outside_the_image_is_clamped_not_wrapped() {
        let band = size(px(100.), px(100.));
        let (offset, blit) = region(256, 256, (999, 999, 800, 800)).source_blit(band);
        assert!(f(offset.x).is_finite() && f(offset.y).is_finite());
        assert!(
            f(blit.width) > 0. && f(blit.height) > 0.,
            "no zero-sized divides"
        );
        // A crop that starts exactly at the far edge still has a one-pixel floor.
        let (offset, blit) = region(256, 256, (256, 256, 0, 0)).source_blit(band);
        assert!(f(blit.width) >= 100. && f(offset.x) <= -100.);
    }

    #[test]
    fn decodes_rgba_and_swaps_to_bgra() {
        let mut img = Image {
            data: vec![1, 2, 3, 4],
            ..red_pixel()
        };
        let (data, w, h) = decode(&mut img).unwrap();
        assert_eq!((w, h), (1, 1));
        // Red/blue swapped: RGBA [1,2,3,4] → BGRA [3,2,1,4].
        assert_eq!(data.as_bytes(0).unwrap(), &[3, 2, 1, 4]);
    }

    #[test]
    fn same_id_replaces_in_place() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        store.place(placed(7, 1));
        assert_eq!(
            store.snapshot().len(),
            1,
            "a re-transmit replaces, not stacks"
        );
    }

    #[test]
    fn anonymous_images_coexist() {
        let store = ImageStore::new();
        store.place(placed(0, 0));
        store.place(placed(0, 0));
        assert_eq!(
            store.snapshot().len(),
            2,
            "id 0 is a fresh placement each time"
        );
    }

    #[test]
    fn delete_all_clears_everything() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        store.delete(&ImageDelete {
            target: b'A',
            id: 0,
            placement: 0,
        });
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn delete_by_id_leaves_others() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        store.delete(&ImageDelete {
            target: b'i',
            id: 1,
            placement: 0,
        });
        let left = store.snapshot();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, 2);
    }

    #[test]
    fn unknown_selector_is_a_no_op() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        // `z` (by z-index) isn't modeled; the image must survive.
        store.delete(&ImageDelete {
            target: b'z',
            id: 0,
            placement: 0,
        });
        assert_eq!(store.snapshot().len(), 1);
    }

    #[test]
    fn overflow_drops_the_oldest() {
        let store = ImageStore::new();
        for i in 0..(MAX_IMAGES as u32 + 5) {
            store.place(placed(i + 1, 0));
        }
        let left = store.snapshot();
        assert_eq!(left.len(), MAX_IMAGES);
        assert_eq!(left[0].id, 6, "the five oldest aged out");
    }

    #[test]
    fn replacing_a_frame_retires_the_old_render_image() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        let image = store.snapshot().pop().unwrap();
        assert!(store.claim_for_paint(&image));
        // A same-id re-transmit (what a 60fps browser does) must retire the old
        // frame's render image so the paint path can evict its atlas tile.
        store.place(placed(7, 1));
        assert_eq!(store.snapshot().len(), 1, "still one live placement");
        assert_eq!(
            store.take_retired().len(),
            1,
            "the superseded frame is retired"
        );
        assert!(store.take_retired().is_empty(), "draining is one-shot");
    }

    #[test]
    fn deletes_and_clear_retire_render_images() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        for image in store.snapshot() {
            assert!(store.claim_for_paint(&image));
        }
        let _ = store.take_retired(); // drain the (none) from placement
        store.delete(&ImageDelete {
            target: b'I',
            id: 1,
            placement: 0,
        });
        assert_eq!(
            store.take_retired().len(),
            1,
            "`d=I` frees the image, so its atlas tile is retired"
        );
        store.clear();
        assert_eq!(
            store.take_retired().len(),
            1,
            "clear retires the survivor too"
        );
    }

    /// A sender that owns its viewport repaints like this: delete every
    /// placement (`d=a`), rewrite the text, then place the image again (`a=p`).
    /// The pixels must survive the delete, and the placement must not retire
    /// them — that is the whole reason lowercase and uppercase selectors differ.
    #[test]
    fn placements_are_reusable_after_a_placement_only_delete() {
        let store = ImageStore::new();
        store.place(placed(7, 0));
        let uploaded = store.snapshot().pop().unwrap();
        assert!(store.claim_for_paint(&uploaded));
        let _ = store.take_retired();

        store.delete(&ImageDelete {
            target: b'a',
            id: 0,
            placement: 0,
        });
        assert!(store.snapshot().is_empty(), "the placement is gone");
        assert!(
            store.take_retired().is_empty(),
            "`d=a` keeps the pixels, so nothing is evicted from the atlas"
        );

        assert!(
            store.place_at(&placement(7, 0, 4, 2), 12, 3),
            "the upload is still there to place"
        );
        let again = store.snapshot();
        assert_eq!(again.len(), 1);
        assert_eq!((again[0].anchor_row, again[0].anchor_col), (12, 3));
        assert_eq!((again[0].cols, again[0].rows), (4, 2));
        assert!(
            Arc::ptr_eq(&again[0].data, &uploaded.data),
            "placed from the stored pixels, not re-decoded"
        );
    }

    #[test]
    fn delete_all_frees_the_upload_so_a_placement_cannot_find_it() {
        let store = ImageStore::new();
        store.place(placed(7, 0));
        store.delete(&ImageDelete {
            target: b'A',
            id: 0,
            placement: 0,
        });
        assert!(
            !store.place_at(&placement(7, 0, 2, 2), 0, 0),
            "`d=A` freed the image; the sender has to transmit again"
        );
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn a_second_placement_without_an_id_is_a_second_placement() {
        // kitty lets one image be on screen more than once; a sender that wants a
        // single copy deletes its placements first (`d=a`), which is what a
        // repainting TUI does.
        let store = ImageStore::new();
        store.place(placed(7, 0));
        assert!(store.place_at(&placement(7, 0, 4, 2), 1, 0));
        assert!(store.place_at(&placement(7, 0, 4, 2), 9, 0));
        let placed = store.snapshot();
        assert_eq!(placed.len(), 3, "the transmission plus two placements");
        assert_eq!(placed.last().unwrap().anchor_row, 9);
    }

    #[test]
    fn a_named_placement_replaces_itself() {
        let store = ImageStore::new();
        store.place(placed(7, 0));
        assert!(store.place_at(&placement(7, 1, 2, 1), 1, 0));
        assert!(store.place_at(&placement(7, 1, 2, 1), 4, 0));
        let placed = store.snapshot();
        assert_eq!(placed.len(), 2, "the transmission and one named placement");
        assert_eq!(placed.last().unwrap().anchor_row, 4);
    }

    #[test]
    fn numbered_placements_of_one_image_coexist() {
        let store = ImageStore::new();
        store.place(placed(7, 0));
        store.delete(&ImageDelete {
            target: b'a',
            id: 0,
            placement: 0,
        });
        assert!(store.place_at(&placement(7, 1, 2, 1), 0, 0));
        assert!(store.place_at(&placement(7, 2, 2, 1), 3, 0));
        assert_eq!(
            store.snapshot().len(),
            2,
            "distinct `p=` ids are distinct placements"
        );
        // And a delete scoped to one of them leaves the other alone.
        store.delete(&ImageDelete {
            target: b'p',
            id: 0,
            placement: 1,
        });
        let left = store.snapshot();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].placement, 2);
    }

    #[test]
    fn a_placement_of_an_unknown_id_is_refused() {
        let store = ImageStore::new();
        assert!(!store.place_at(&placement(99, 0, 2, 1), 0, 0));
        assert!(store.snapshot().is_empty());
    }

    #[test]
    fn oversized_named_uploads_are_rejected_without_evicting_other_images() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        let original = store.snapshot().pop().unwrap();
        assert!(store.claim_for_paint(&original));

        // These dimensions exercise byte accounting without allocating 64 MiB.
        let mut oversized = placed(2, 0);
        oversized.width_px = 4096;
        oversized.height_px = 4097;
        store.place(oversized.clone());
        assert_eq!(store.snapshot().len(), 1);
        assert!(store.place_at(&placement(1, 0, 1, 1), 0, 0));
        assert!(!store.place_at(&placement(2, 0, 1, 1), 0, 0));
        store.file(oversized);
        assert!(!store.place_at(&placement(2, 0, 1, 1), 0, 0));
        assert!(store.take_retired().is_empty());
        let released = store.take_for_release();
        assert_eq!(released.len(), 1);
        assert!(Arc::ptr_eq(&released[0], &original.data));
    }

    #[test]
    fn oversized_replacement_retires_old_pixels_and_leaves_no_placement() {
        for file_only in [false, true] {
            let store = ImageStore::new();
            store.place(placed(7, 1));
            let original = store.snapshot().pop().unwrap();
            assert!(store.claim_for_paint(&original));
            let mut oversized = placed(7, 1);
            oversized.width_px = 4096;
            oversized.height_px = 4097;
            if file_only {
                store.file(oversized);
            } else {
                store.place(oversized);
            }
            assert!(store.snapshot().is_empty());
            assert!(!store.claim_for_paint(&original));
            assert!(!store.place_at(&placement(7, 0, 1, 1), 0, 0));
            let retired = store.take_retired();
            assert_eq!(retired.len(), 1);
            assert!(Arc::ptr_eq(&retired[0], &original.data));
            assert!(store.take_for_release().is_empty());
        }
    }

    #[test]
    fn an_image_at_the_byte_budget_can_be_placed_again_and_released() {
        let store = ImageStore::new();
        let mut image = placed(9, 0);
        image.width_px = 4096;
        image.height_px = 4096;
        store.place(image);
        let original = store.snapshot().pop().unwrap();
        assert!(store.claim_for_paint(&original));
        assert!(store.place_at(&placement(9, 0, 1, 1), 0, 0));
        let released = store.take_for_release();
        assert_eq!(released.len(), 1);
        assert!(Arc::ptr_eq(&released[0], &original.data));
    }

    #[test]
    fn the_byte_budget_evicts_the_oldest_uploads() {
        let store = ImageStore::new();
        // 1024×2048 RGBA is 8 MiB by the store's accounting, so eight fit in
        // the 64 MiB budget and the ninth sheds the oldest.
        let big = |id: u32| {
            let mut img = placed(id, 0);
            img.width_px = 1024;
            img.height_px = 2048;
            img
        };
        for id in 1..=8 {
            store.place(big(id));
        }
        assert_eq!(store.snapshot().len(), 8);
        store.place(big(9));
        let left = store.snapshot();
        assert_eq!(left.len(), 8, "the budget holds");
        assert!(!left.iter().any(|p| p.id == 1), "the oldest went first");
        assert!(
            !store.place_at(&placement(1, 0, 1, 1), 0, 0),
            "an evicted upload can no longer be placed"
        );
        assert!(store.place_at(&placement(9, 0, 1, 1), 0, 0));
    }

    #[test]
    fn unpainted_replacements_do_not_accumulate_retired_pixels() {
        let store = ImageStore::new();
        for _ in 0..100 {
            store.place(placed(7, 1));
        }
        assert_eq!(store.snapshot().len(), 1);
        assert!(
            store.take_retired().is_empty(),
            "a background tab never uploaded these frames to the atlas"
        );
    }

    #[test]
    fn release_drains_retired_and_current_atlas_images() {
        let store = ImageStore::new();
        store.place(placed(1, 0));
        store.place(placed(2, 0));
        for image in store.snapshot() {
            assert!(store.claim_for_paint(&image));
        }
        store.delete(&delete_id(1));

        assert_eq!(
            store.take_for_release().len(),
            2,
            "release evicts both a retired frame and the current painted frame"
        );
        assert!(store.snapshot().is_empty());
        assert!(store.take_for_release().is_empty());
    }

    #[test]
    fn stale_snapshot_cannot_be_claimed_after_replacement() {
        let store = ImageStore::new();
        store.place(placed(7, 1));
        let stale = store.snapshot().pop().unwrap();
        store.place(placed(7, 1));

        assert!(
            !store.claim_for_paint(&stale),
            "a snapshot replaced before paint must not allocate an orphan atlas tile"
        );
    }

    fn frame(id: u32) -> PendingFrame {
        PendingFrame {
            img: Image { id, ..red_pixel() },
            anchor_row: 0,
            anchor_col: 0,
        }
    }

    fn delete_id(id: u32) -> ImageDelete {
        ImageDelete {
            target: b'I',
            id,
            placement: 0,
        }
    }

    #[test]
    fn screens_isolate_uploads_and_reclaim_both_atlases() {
        let store = ImageStore::new();
        let primary = store.for_screen(false);
        let alternate = store.for_screen(true);
        primary.place(placed(7, 0));
        alternate.place(placed(7, 0));
        let main_image = primary.snapshot().pop().unwrap();
        let alt_image = alternate.snapshot().pop().unwrap();
        assert!(primary.claim_for_paint(&main_image));
        assert!(alternate.claim_for_paint(&alt_image));
        alternate.clear_screen();
        assert!(alternate.snapshot().is_empty());
        assert_eq!(primary.snapshot().len(), 1);
        assert_eq!(store.take_retired().len(), 1);
        assert_eq!(store.take_for_release().len(), 1);
    }

    #[test]
    fn screen_workers_keep_in_flight_uploads_on_their_screen() {
        use std::sync::Barrier;
        let store = ImageStore::new();
        let primary = store.for_screen(false);
        let alternate = store.for_screen(true);
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let main_worker = DecodeWorker::spawn_with_decoder(primary.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });
        let alt_worker = DecodeWorker::spawn(alternate.clone(), || {});
        main_worker.submit(frame(7));
        entered.wait();
        alt_worker.submit(frame(7));
        drop(alt_worker);
        assert_eq!(alternate.snapshot().len(), 1);
        assert!(primary.snapshot().is_empty());
        release.wait();
        drop(main_worker);
        assert_eq!(primary.snapshot().len(), 1);
        assert_eq!(alternate.snapshot().len(), 1);
    }

    #[test]
    fn clearing_alternate_cancels_in_flight_and_preserves_primary() {
        use std::sync::Barrier;
        let store = ImageStore::new();
        let primary = store.for_screen(false);
        let alternate = store.for_screen(true);
        primary.place(placed(7, 0));
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(alternate.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });
        worker.submit(frame(7));
        entered.wait();
        worker.clear_screen();
        release.wait();
        drop(worker);
        assert!(alternate.snapshot().is_empty());
        assert_eq!(primary.snapshot().len(), 1);
    }

    /// The worker decodes off-thread and places what it receives. A single frame
    /// lands in the store, at the anchor the reader captured.
    #[test]
    fn worker_decodes_and_places_off_thread() {
        let store = ImageStore::new();
        let woken = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w = woken.clone();
        let worker = DecodeWorker::spawn(store.clone(), move || {
            w.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        worker.submit(frame(7));
        drop(worker); // joins the thread, so the decode is finished on return
        let placed = store.snapshot();
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].id, 7);
        assert!(
            woken.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "a successful decode wakes the view"
        );
    }

    /// A burst of same-id frames (what a re-transmitting browser produces faster
    /// than the decoder drains) collapses to a single live placement — stale
    /// frames are coalesced away rather than each costing an inflate. The store's
    /// own same-id replacement guarantees the end state even if the worker only
    /// sees them one at a time, so this asserts the invariant the pipeline keeps.
    #[test]
    fn worker_coalesces_a_same_id_burst_to_one_placement() {
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        for _ in 0..50 {
            worker.submit(frame(9));
        }
        drop(worker); // drains + joins
        assert_eq!(
            store.snapshot().len(),
            1,
            "a same-id burst leaves exactly one live frame"
        );
    }

    #[test]
    fn same_id_burst_is_bounded_before_decoder_can_drain() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let blocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store, || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                if !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });

        worker.submit(frame(9));
        entered.wait();
        for _ in 0..16 {
            worker.submit(frame(9));
        }
        let pending = worker.pending_frames();
        release.wait();
        drop(worker);

        assert_eq!(
            pending, 1,
            "same-id frames must replace the pending frame before decode"
        );
    }

    #[test]
    fn delete_cancels_a_frame_already_being_decoded() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(frame(9));
        entered.wait();
        worker.delete(&delete_id(9));
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().is_empty(),
            "an in-flight frame deleted before decode completed must stay deleted"
        );
    }

    #[test]
    fn delete_all_cancels_an_anonymous_frame_already_being_decoded() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(frame(0));
        entered.wait();
        worker.delete(&ImageDelete {
            target: b'A',
            id: 0,
            placement: 0,
        });
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().is_empty(),
            "delete-all must cancel anonymous in-flight frames too"
        );
    }

    #[test]
    fn retransmit_after_delete_wins_over_the_old_in_flight_frame() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let blocked = Arc::new(AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                if !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });

        worker.submit(frame(9));
        entered.wait();
        worker.delete(&delete_id(9));
        let mut replacement = frame(9);
        replacement.anchor_row = 42;
        worker.submit(replacement);
        release.wait();
        drop(worker);

        let placed = store.snapshot();
        assert_eq!(placed.len(), 1);
        assert_eq!(
            placed[0].anchor_row, 42,
            "the pre-delete decode must not overwrite its retransmission"
        );
    }

    /// A sender that owns its viewport deletes its placements on every repaint
    /// and then places the image again. When that delete lands while the upload
    /// is still decoding, the upload must not be thrown away — the sender thinks
    /// it has already uploaded and will only ever place it — but it must not be
    /// drawn either, because in stream order the delete came second. Drawing it
    /// anyway leaves an image the sender has deleted painted over whatever it
    /// draws in its place, which is what this used to do.
    #[test]
    fn a_placement_only_delete_stops_an_in_flight_upload_from_placing() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(frame(7));
        entered.wait();
        worker.delete(&ImageDelete {
            target: b'a',
            id: 0,
            placement: 0,
        });
        assert!(
            !store.place_at(&placement(7, 0, 4, 2), 0, 0),
            "the pixels are still decoding, so there is nothing to place yet"
        );
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().is_empty(),
            "the delete is the later command, so nothing may be drawn"
        );
        assert!(
            store.place_at(&placement(7, 0, 4, 2), 5, 0),
            "the upload was still filed, so the sender's next a=p finds it"
        );
        let placed = store.snapshot();
        assert_eq!(placed.len(), 1);
        assert_eq!(placed[0].anchor_row, 5);
    }

    /// The same delete arriving while one upload is decoding and another is
    /// still queued: neither may place, both must be filed.
    #[test]
    fn a_placement_only_delete_marks_queued_and_in_flight_frames_alike() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let blocked = Arc::new(AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            let blocked = blocked.clone();
            move |img| {
                if !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });

        worker.submit(frame(7));
        entered.wait();
        worker.submit(frame(8));
        worker.delete(&ImageDelete {
            target: b'a',
            id: 0,
            placement: 0,
        });
        release.wait();
        drop(worker);

        assert!(
            store.snapshot().is_empty(),
            "neither the decoding frame nor the queued one may place"
        );
        assert!(store.place_at(&placement(7, 0, 2, 1), 0, 0));
        assert!(store.place_at(&placement(8, 0, 2, 1), 3, 0));
        assert_eq!(store.snapshot().len(), 2, "both uploads survived");
    }

    #[test]
    fn pi_repaint_during_png_decode_places_the_uploaded_image() {
        use std::sync::Barrier;
        use tty7_core::core::kitty_graphics::{Event, GraphicsParser};

        // Pi 1.7's encodeKitty and deleteAllKittyPlacements output, with a
        // one-pixel PNG. Run the commands through the daemon frame format too.
        let mut parser = GraphicsParser::new();
        let Some(Event::Image(image)) = parser.feed(b"Ga=T,f=100,q=2,c=2,r=1,i=7;iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==") else {
            panic!("expected Pi's PNG upload");
        };
        let image = Image::decode_frame_owned(image.encode_frame()).unwrap();
        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });
        worker.submit(PendingFrame {
            img: image,
            anchor_row: 0,
            anchor_col: 0,
        });
        entered.wait();
        let Some(Event::Delete(control)) = parser.feed(b"Ga=d,d=a,q=2") else {
            panic!("expected Pi's placement deletion");
        };
        worker.delete(&ImageDelete::from_control(&control));
        let Some(Event::Place(placement)) = parser.feed(b"Ga=p,i=7,c=2,r=1,q=2") else {
            panic!("expected Pi's replacement");
        };
        assert!(worker.place(&placement, 3, 4));
        release.wait();
        drop(worker);
        let images = store.snapshot();
        assert_eq!(images.len(), 1);
        assert_eq!((images[0].anchor_row, images[0].anchor_col), (3, 4));
        assert_eq!((images[0].cols, images[0].rows), (2, 1));
    }

    #[test]
    fn transmit_only_survives_the_wire_and_waits_for_a_placement() {
        use tty7_core::core::kitty_graphics::{Event, GraphicsParser};

        let Some(Event::Image(image)) =
            GraphicsParser::new().feed(b"Ga=t,f=32,s=1,v=1,i=7;/wAA/w==")
        else {
            panic!("expected an upload");
        };
        let image = Image::decode_frame_owned(image.encode_frame()).unwrap();
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        worker.submit(PendingFrame {
            img: image,
            anchor_row: 0,
            anchor_col: 0,
        });
        drop(worker);
        assert!(store.snapshot().is_empty(), "a=t must not draw");
        assert!(store.place_at(&placement(7, 0, 2, 1), 3, 0));
        assert_eq!(store.snapshot()[0].anchor_row, 3);
    }

    /// An uppercase delete does throw the upload away, in-flight included: the
    /// sender freed the image, so there is nothing left for a placement to find.
    #[test]
    fn a_freeing_delete_discards_an_in_flight_upload() {
        use std::sync::Barrier;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });

        worker.submit(frame(7));
        entered.wait();
        worker.delete(&delete_id(7));
        release.wait();
        drop(worker);

        assert!(store.snapshot().is_empty());
        assert!(
            !store.place_at(&placement(7, 0, 2, 1), 0, 0),
            "the image was freed, so its pixels must not be filed after it"
        );
    }

    #[test]
    fn pending_placements_follow_deletes_and_wake_after_decode() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let wakes = Arc::new(AtomicUsize::new(0));
        let worker = DecodeWorker::spawn_with_decoder(
            store.clone(),
            {
                let wakes = wakes.clone();
                move || {
                    wakes.fetch_add(1, Ordering::SeqCst);
                }
            },
            {
                let entered = entered.clone();
                let release = release.clone();
                move |img| {
                    entered.wait();
                    release.wait();
                    decode(img)
                }
            },
        );
        worker.submit(frame(7));
        entered.wait();
        worker.delete(&ImageDelete {
            target: b'a',
            id: 0,
            placement: 0,
        });
        assert!(worker.place(&placement(7, 1, 4, 2), 5, 6));
        worker.delete(&ImageDelete {
            target: b'p',
            id: 7,
            placement: 1,
        });
        assert!(worker.place(&placement(7, 2, 3, 1), 8, 9));
        release.wait();
        drop(worker);
        let images = store.snapshot();
        assert_eq!(images.len(), 1);
        assert_eq!(
            (
                images[0].placement,
                images[0].anchor_row,
                images[0].anchor_col
            ),
            (2, 8, 9)
        );
        assert_eq!((images[0].cols, images[0].rows), (3, 1));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn freeing_a_deferred_placement_discards_the_pending_upload() {
        use std::sync::Barrier;
        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                entered.wait();
                release.wait();
                decode(img)
            }
        });
        worker.submit(frame(7));
        entered.wait();
        assert!(worker.place(&placement(7, 2, 1, 1), 0, 0));
        worker.delete(&ImageDelete {
            target: b'P',
            id: 7,
            placement: 2,
        });
        assert!(!worker.place(&placement(7, 3, 1, 1), 0, 0));
        release.wait();
        drop(worker);
        assert!(store.snapshot().is_empty());
        assert!(!store.place_at(&placement(7, 0, 1, 1), 0, 0));
    }

    #[test]
    fn placements_wait_for_the_latest_queued_upload() {
        use std::sync::Barrier;
        let store = ImageStore::new();
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let blocked = Arc::new(AtomicBool::new(false));
        let worker = DecodeWorker::spawn_with_decoder(store.clone(), || {}, {
            let entered = entered.clone();
            let release = release.clone();
            move |img| {
                if !blocked.swap(true, Ordering::SeqCst) {
                    entered.wait();
                    release.wait();
                }
                decode(img)
            }
        });
        worker.submit(frame(1));
        entered.wait();
        worker.submit(frame(7));
        assert!(worker.place(&placement(7, 1, 1, 1), 1, 0));
        let mut replacement = frame(7);
        replacement.anchor_row = 4;
        worker.submit(replacement);
        assert!(worker.place(&placement(7, 2, 1, 1), 8, 0));
        assert!(worker.place(&placement(7, 0, 1, 1), 9, 0));
        release.wait();
        drop(worker);
        let images = store.snapshot();
        let rows: Vec<_> = images
            .iter()
            .filter(|img| img.id == 7)
            .map(|img| img.anchor_row)
            .collect();
        assert_eq!(rows, vec![4, 8, 9]);
    }

    /// Distinct ids are independent placements — coalescing is per id, so two
    /// different images both survive.
    #[test]
    fn worker_keeps_distinct_ids() {
        let store = ImageStore::new();
        let worker = DecodeWorker::spawn(store.clone(), || {});
        worker.submit(frame(1));
        worker.submit(frame(2));
        drop(worker);
        let mut ids: Vec<u32> = store.snapshot().iter().map(|p| p.id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2]);
    }
}
