//! Standalone graphics replay bookkeeping. Positions count passthrough text bytes.
//!
//! The owner must append text and events in stream order, evict the exact oldest
//! text bytes, and interleave `events()` with retained text at their positions.
//! Boundary seeds restore uploads. A separate bounded live model reconstructs
//! placements after chronological replay, including those older than the ring.
//! Its anchors approximate full-screen scrolling using 10,000 shadow history
//! rows. History saturation, partial-region scrolls, insert/delete lines, and
//! resize reflow or clipping can move images differently from these anchors.
//! The shadow does not track image clipping or remove offscreen placements.
//! Decoded upload budget follows client RGBA dimensions (PNG IHDR); an extra
//! 64 MiB encoded budget per screen bounds retained wire frames. Anonymous
//! placements share a separate 64 MiB wire budget and must fit an anchor frame,
//! unlike the client, which only limits their count. Malformed payloads are not
//! decoded here, so they may occupy quota until the next reset.

use std::collections::VecDeque;

use super::graphics_shadow::GraphicsShadow;
use crate::core::kitty_graphics::{Image, ImageDelete, Placement, WireFormat};
use crate::core::term_modes::{ALT_SCREEN, TerminalModes};
use crate::daemon::protocol::{DaemonMsg, WinSize};

const MAX_UPLOADS: usize = 256;
const MAX_UPLOAD_BYTES: usize = 64 << 20;
const MAX_PLACEMENTS: usize = 256;
const MAX_EVENTS: usize = 1024;
const MAX_EVENT_BYTES: usize = 128 << 20;

#[derive(Clone, Default)]
struct Screen {
    uploads: VecDeque<(u32, Vec<u8>)>,
    bytes: usize,
    placements: VecDeque<(u32, u32)>,
}

impl Screen {
    fn forget(&mut self, id: u32) {
        if let Some(i) = self.uploads.iter().position(|entry| entry.0 == id) {
            self.bytes -= self.uploads.remove(i).unwrap().1.len();
            self.placements.retain(|p| p.0 != id);
        }
    }

    fn apply(&mut self, msg: &DaemonMsg) {
        match msg {
            DaemonMsg::Image(frame) => {
                let Some(image) = Image::decode_frame(frame) else {
                    return;
                };
                if image.id != 0 {
                    self.forget(image.id);
                    if frame.len() > MAX_UPLOAD_BYTES {
                        return;
                    }
                    self.bytes += frame.len();
                    self.uploads.push_back((image.id, frame.clone()));
                    while self.uploads.len() > MAX_UPLOADS || self.bytes > MAX_UPLOAD_BYTES {
                        let id = self.uploads.front().unwrap().0;
                        self.forget(id);
                    }
                }
                if !image.transmit_only {
                    if image.id != 0 {
                        self.placements
                            .retain(|p| *p != (image.id, image.placement));
                    }
                    self.placements.push_back((image.id, image.placement));
                }
            }
            DaemonMsg::PlaceImage(frame) => {
                let Some(p) = Placement::decode_frame(frame) else {
                    return;
                };
                if !self.uploads.iter().any(|entry| entry.0 == p.id) {
                    return;
                }
                if p.placement != 0 {
                    self.placements
                        .retain(|entry| *entry != (p.id, p.placement));
                }
                self.placements.push_back((p.id, p.placement));
            }
            DaemonMsg::DeleteImage(frame) => {
                let Some(d) = ImageDelete::decode(frame) else {
                    return;
                };
                match d.target {
                    b'a' => self.placements.clear(),
                    b'A' => *self = Self::default(),
                    b'i' => self.placements.retain(|p| p.0 != d.id),
                    b'I' => {
                        self.placements.retain(|p| p.0 != d.id);
                        self.forget(d.id);
                    }
                    b'p' | b'P' => {
                        let ids: Vec<u32> = self
                            .placements
                            .iter()
                            .filter(|p| p.1 == d.placement && (d.id == 0 || p.0 == d.id))
                            .map(|p| p.0)
                            .collect();
                        self.placements
                            .retain(|p| !(p.1 == d.placement && (d.id == 0 || p.0 == d.id)));
                        if d.target == b'P' {
                            for id in ids {
                                self.forget(id);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        while self.placements.len() > MAX_PLACEMENTS {
            self.placements.pop_front();
        }
    }
}

#[derive(Clone)]
struct Entry {
    pos: u64,
    alt: bool,
    generation: u64,
    msg: DaemonMsg,
    size: usize,
    geometry: WinSize,
}

#[derive(Clone)]
struct LivePlacement {
    id: u32,
    placement: u32,
    row: i64,
    col: u32,
    image: bool,
    frame: Vec<u8>,
}

#[derive(Default)]
struct LiveScreen {
    uploads: VecDeque<(u32, Vec<u8>, usize)>,
    placements: VecDeque<LivePlacement>,
}

impl LiveScreen {
    fn forget(&mut self, id: u32) {
        self.uploads.retain(|(i, _, _)| *i != id);
        self.placements.retain(|p| p.id != id);
    }

    fn apply(&mut self, msg: &DaemonMsg, row: i64, col: u32) {
        match msg {
            DaemonMsg::Image(frame) => {
                let Some(img) = Image::decode_frame(frame) else {
                    return;
                };
                if img.id != 0 {
                    self.forget(img.id);
                    // PNG dimensions come from IHDR, not the optional Kitty s/v fields.
                    let (width, height) = if img.format == WireFormat::Png
                        && img.data.len() >= 24
                        && &img.data[..8] == b"\x89PNG\r\n\x1a\n"
                    {
                        (
                            u32::from_be_bytes(img.data[16..20].try_into().unwrap()),
                            u32::from_be_bytes(img.data[20..24].try_into().unwrap()),
                        )
                    } else {
                        (img.width, img.height)
                    };
                    let decoded = (width as usize)
                        .saturating_mul(height as usize)
                        .saturating_mul(4);
                    if decoded > MAX_UPLOAD_BYTES || frame.len() > MAX_UPLOAD_BYTES {
                        return;
                    }
                    self.uploads.push_back((img.id, frame.clone(), decoded));
                }
                if !img.transmit_only {
                    let (image, frame) = if img.id == 0 {
                        // Anchor metadata adds 14 wire bytes.
                        if frame.len() > crate::daemon::protocol::MAX_FRAME - 14 {
                            return;
                        }
                        (true, frame.clone())
                    } else {
                        let p = Placement {
                            id: img.id,
                            placement: img.placement,
                            cols: img.cols,
                            rows: img.rows,
                            src_x: img.src_x,
                            src_y: img.src_y,
                            src_w: img.src_w,
                            src_h: img.src_h,
                            cell_x: img.cell_x,
                            cell_y: img.cell_y,
                            z_index: img.z_index,
                        };
                        (false, p.encode_frame())
                    };
                    self.placements.push_back(LivePlacement {
                        id: img.id,
                        placement: img.placement,
                        row,
                        col,
                        image,
                        frame,
                    });
                }
            }
            DaemonMsg::PlaceImage(frame) => {
                let Some(p) = Placement::decode_frame(frame) else {
                    return;
                };
                if !self.uploads.iter().any(|(id, _, _)| *id == p.id) {
                    return;
                }
                if p.placement != 0 {
                    self.placements
                        .retain(|old| old.id != p.id || old.placement != p.placement);
                }
                self.placements.push_back(LivePlacement {
                    id: p.id,
                    placement: p.placement,
                    row,
                    col,
                    image: false,
                    frame: frame.clone(),
                });
            }
            DaemonMsg::DeleteImage(frame) => {
                let Some(d) = ImageDelete::decode(frame) else {
                    return;
                };
                match d.target {
                    b'a' => self.placements.clear(),
                    b'A' => *self = Self::default(),
                    b'i' => self.placements.retain(|p| p.id != d.id),
                    b'I' => self.forget(d.id),
                    b'p' | b'P' => {
                        let ids: Vec<_> = self
                            .placements
                            .iter()
                            .filter(|p| p.placement == d.placement && (d.id == 0 || p.id == d.id))
                            .map(|p| p.id)
                            .collect();
                        self.placements.retain(|p| {
                            !(p.placement == d.placement && (d.id == 0 || p.id == d.id))
                        });
                        if d.target == b'P' {
                            for id in ids {
                                if id != 0 {
                                    self.forget(id);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        while self.uploads.len() > MAX_UPLOADS
            || self
                .uploads
                .iter()
                .map(|(_, _, decoded)| *decoded)
                .sum::<usize>()
                > MAX_UPLOAD_BYTES
            || self.uploads.iter().map(|(_, f, _)| f.len()).sum::<usize>() > MAX_UPLOAD_BYTES
        {
            let id = self.uploads.front().unwrap().0;
            self.forget(id);
        }
        while self.placements.len() > MAX_PLACEMENTS
            || self
                .placements
                .iter()
                .filter(|p| p.image)
                .map(|p| p.frame.len())
                .sum::<usize>()
                > MAX_UPLOAD_BYTES
        {
            self.placements.pop_front();
        }
    }
}

/// Bounded boundary state and retained chronological graphics events.
pub struct GraphicsReplay {
    end: u64,
    head: u64,
    shadow: GraphicsShadow,
    live_screens: [LiveScreen; 2],
    screen_tops: [i64; 2],
    saw_graphics: bool,
    live_modes: TerminalModes,
    head_modes: TerminalModes,
    generation: u64,
    head_generation: u64,
    screens: [Screen; 2],
    events: VecDeque<Entry>,
    event_bytes: usize,
}

impl Default for GraphicsReplay {
    fn default() -> Self {
        Self::new()
    }
}

// The client clears the alternate store on entry, even when a chunk contains
// multiple switches. TerminalModes handles split and embedded escape sequences.
fn advance(modes: &mut TerminalModes, bytes: &[u8], mut entered: impl FnMut()) {
    let mut start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if !matches!(b, b'h' | b'l' | b'c') {
            continue;
        }
        let before = modes.is_on(ALT_SCREEN);
        modes.feed(&bytes[start..=i]);
        if !before && modes.is_on(ALT_SCREEN) {
            entered();
        }
        start = i + 1;
    }
    modes.feed(&bytes[start..]);
    modes.take_queries();
}

impl GraphicsReplay {
    pub fn new() -> Self {
        Self {
            end: 0,
            head: 0,
            shadow: GraphicsShadow::new(
                WinSize {
                    cols: 80,
                    rows: 24,
                    cell_w: 8,
                    cell_h: 16,
                },
                10_000,
            ),
            live_screens: [LiveScreen::default(), LiveScreen::default()],
            screen_tops: [0, 0],
            saw_graphics: false,
            live_modes: TerminalModes::new(),
            head_modes: TerminalModes::new(),
            generation: 0,
            head_generation: 0,
            screens: [Screen::default(), Screen::default()],
            events: VecDeque::new(),
            event_bytes: 0,
        }
    }

    /// Start at stream position zero with terminal modes established by a
    /// prelude that is not part of the tracked text stream.
    #[cfg(any(unix, test))]
    pub fn with_head_prelude(prelude: &[u8]) -> Self {
        let mut replay = Self::new();
        advance(&mut replay.head_modes, prelude, || {});
        replay.live_modes = replay.head_modes.clone();
        replay.shadow.feed(prelude);
        replay
    }

    /// Append passthrough bytes after all preceding graphics events.
    pub fn append_text(&mut self, bytes: &[u8]) {
        self.end = self
            .end
            .checked_add(bytes.len() as u64)
            .expect("graphics text position overflow");
        let mut start = 0;
        for (i, &b) in bytes.iter().enumerate() {
            if !matches!(b, b'h' | b'l' | b'c') {
                continue;
            }
            self.shadow.feed(&bytes[start..i]);
            self.live_modes.feed(&bytes[start..i]);
            let before = self.live_modes.is_on(ALT_SCREEN);
            self.screen_tops[before as usize] = self.shadow.screen_top();
            self.shadow.feed(&bytes[i..=i]);
            self.live_modes.feed(&bytes[i..=i]);
            let after = self.live_modes.is_on(ALT_SCREEN);
            if !before && after {
                self.generation += 1;
                self.live_screens[1] = LiveScreen::default();
                self.screen_tops[1] = 0;
            }
            self.screen_tops[after as usize] = self.shadow.screen_top();
            start = i + 1;
        }
        self.shadow.feed(&bytes[start..]);
        self.live_modes.feed(&bytes[start..]);
        self.live_modes.take_queries();
        self.screen_tops[self.live_modes.is_on(ALT_SCREEN) as usize] = self.shadow.screen_top();
    }

    /// Queue a graphics message and geometry at the current absolute byte position.
    /// Returns the unchanged message on unsupported type or capacity exhaustion.
    /// On exhaustion the caller must advance the boundary and retry, or abandon
    /// this replay model; skipping an event would make later replay incorrect.
    pub fn event(&mut self, msg: DaemonMsg, geometry: WinSize) -> Result<(), Box<DaemonMsg>> {
        let size = match &msg {
            DaemonMsg::Image(b) | DaemonMsg::PlaceImage(b) | DaemonMsg::DeleteImage(b) => b.len(),
            _ => return Err(Box::new(msg)),
        };
        // Identical consecutive deletes at the same stream position are
        // idempotent. Keeping every copy can evict an unrelated, still-visible
        // placement from the bounded replay history without changing the screen.
        if let DaemonMsg::DeleteImage(bytes) = &msg
            && self.events.back().is_some_and(|last| {
                last.pos == self.end
                    && last.alt == self.live_modes.is_on(ALT_SCREEN)
                    && last.generation == self.generation
                    && matches!(&last.msg, DaemonMsg::DeleteImage(previous) if previous == bytes)
            })
        {
            return Ok(());
        }
        if self.events.len() == MAX_EVENTS || size > MAX_EVENT_BYTES - self.event_bytes {
            return Err(Box::new(msg));
        }
        let alt = self.live_modes.is_on(ALT_SCREEN) as usize;
        let (row, col) = self.shadow.anchor();
        self.screen_tops[alt] = self.shadow.screen_top();
        self.live_screens[alt].apply(&msg, row, col as u32);
        self.saw_graphics = true;
        self.events.push_back(Entry {
            pos: self.end,
            alt: self.live_modes.is_on(ALT_SCREEN),
            generation: self.generation,
            msg,
            size,
            geometry,
        });
        self.event_bytes += size;
        Ok(())
    }

    /// Advance over the exact bytes evicted from the front of the text ring.
    /// Events at the new boundary remain retained and precede its first byte.
    pub fn evict_text(&mut self, bytes: &[u8]) {
        let new_head = self
            .head
            .checked_add(bytes.len() as u64)
            .expect("graphics text position overflow");
        assert!(new_head <= self.end, "eviction exceeds appended text");
        let mut offset = 0;
        while self.events.front().is_some_and(|e| e.pos < new_head) {
            let e = self.events.pop_front().unwrap();
            let next = (e.pos - self.head) as usize;
            advance(&mut self.head_modes, &bytes[offset..next], || {
                self.head_generation += 1;
                self.screens[1] = Screen::default();
            });
            offset = next;
            self.screens[e.alt as usize].apply(&e.msg);
            self.event_bytes -= e.size;
        }
        advance(&mut self.head_modes, &bytes[offset..], || {
            self.head_generation += 1;
            self.screens[1] = Screen::default();
        });
        self.head = new_head;
    }

    pub fn resize(&mut self, size: WinSize) {
        self.shadow.resize(size);
        self.screen_tops[self.live_modes.is_on(ALT_SCREEN) as usize] = self.shadow.screen_top();
    }

    /// Append a bounded live snapshot after chronological replay. Anchors use
    /// history-relative rows; reflow, partial scrolling regions and history
    /// eviction can move image anchors differently from this approximation.
    pub fn snapshot(&self) -> Vec<DaemonMsg> {
        if !self.saw_graphics {
            return Vec::new();
        }
        let mut out = vec![DaemonMsg::GraphicsReset];
        for (alt, screen) in self.live_screens.iter().enumerate() {
            for (_, frame, _) in &screen.uploads {
                let mut frame = frame.clone();
                frame[57] = (frame[57] & !0x0c) | 0x02 | if alt == 0 { 0x04 } else { 0x08 };
                out.push(DaemonMsg::Image(frame));
            }
        }
        for (alt, screen) in self.live_screens.iter().enumerate() {
            for p in &screen.placements {
                out.push(DaemonMsg::GraphicsAnchor {
                    alt: alt != 0,
                    row: p.row - self.screen_tops[alt],
                    col: p.col,
                    image: p.image,
                    frame: p.frame.clone(),
                });
            }
        }
        out.push(DaemonMsg::GraphicsEnd);
        out
    }

    /// Current absolute position of the first retained text byte.
    pub fn head_position(&self) -> u64 {
        self.head
    }

    /// Position of the oldest event, for advancing the graphics checkpoint
    /// just far enough to reclaim space.
    pub fn oldest_event_position(&self) -> Option<u64> {
        self.events.front().map(|event| event.pos)
    }

    /// Fold one event at the checkpoint, preserving later events even when
    /// several share the same text position.
    pub fn fold_oldest_at_boundary(&mut self) -> bool {
        if !self
            .events
            .front()
            .is_some_and(|event| event.pos == self.head)
        {
            return false;
        }
        let event = self.events.pop_front().unwrap();
        self.screens[event.alt as usize].apply(&event.msg);
        self.event_bytes -= event.size;
        true
    }

    /// Upload-only, screen-tagged seed messages at the current boundary.
    /// Send before retained text and events; they do not recreate placements.
    pub fn seeds(&self) -> Vec<DaemonMsg> {
        let mut result = Vec::new();
        for (alt, screen) in self.screens.iter().enumerate() {
            for (_, frame) in &screen.uploads {
                let mut frame = frame.clone();
                frame[57] = (frame[57] & !0x0c) | 0x02 | if alt == 0 { 0x04 } else { 0x08 };
                result.push(DaemonMsg::Image(frame));
            }
        }
        result
    }

    /// Chronological events with absolute text positions and their geometry. For `P`, emits an
    /// additional `I` delete at the same position for every matched image whose
    /// placement existed at the boundary. The client must process these deletes
    /// in order, including on the active screen, before consuming later events.
    pub fn events(&self) -> Vec<(u64, WinSize, DaemonMsg)> {
        let mut screens = self.screens.clone();
        let mut generation = self.head_generation;
        let mut result = Vec::new();
        for e in &self.events {
            if generation != e.generation {
                screens[1] = Screen::default();
                generation = e.generation;
            }
            let screen = &mut screens[e.alt as usize];
            let mut extra = Vec::new();
            if let DaemonMsg::DeleteImage(frame) = &e.msg
                && let Some(d) = ImageDelete::decode(frame)
                && d.target == b'P'
            {
                for &(id, placement) in &screen.placements {
                    if id != 0
                        && placement == d.placement
                        && (d.id == 0 || d.id == id)
                        && !extra.contains(&id)
                    {
                        extra.push(id);
                    }
                }
            }
            screen.apply(&e.msg);
            result.push((e.pos, e.geometry, e.msg.clone()));
            for id in extra {
                result.push((
                    e.pos,
                    e.geometry,
                    DaemonMsg::DeleteImage(
                        ImageDelete {
                            target: b'I',
                            id,
                            placement: 0,
                        }
                        .encode(),
                    ),
                ));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const SIZE: WinSize = WinSize {
        cols: 80,
        rows: 24,
        cell_w: 8,
        cell_h: 16,
    };
    fn image(id: u32, placement: u32) -> DaemonMsg {
        DaemonMsg::Image(
            Image {
                id,
                placement,
                data: vec![1, 2, 3, 4],
                width: 1,
                height: 1,
                ..Image::default()
            }
            .encode_frame(),
        )
    }
    fn delete(target: u8, id: u32, placement: u32) -> DaemonMsg {
        DaemonMsg::DeleteImage(
            ImageDelete {
                target,
                id,
                placement,
            }
            .encode(),
        )
    }
    #[test]
    fn boundary_seeds_and_p_frees_head_placements() {
        let mut r = GraphicsReplay::new();
        r.event(image(7, 4), SIZE).unwrap();
        r.append_text(b"abc");
        r.event(delete(b'P', 0, 4), SIZE).unwrap();
        r.evict_text(b"abc");
        let seeds = r.seeds();
        let DaemonMsg::Image(frame) = &seeds[0] else {
            panic!()
        };
        assert_eq!(frame[57] & 0x0e, 0x06);
        let events = r.events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, 3);
        assert_eq!(events[0].1, SIZE);
        assert_eq!(events[1].1, SIZE);
        assert!(
            matches!(&events[1].2, DaemonMsg::DeleteImage(b) if ImageDelete::decode(b).unwrap().target == b'I')
        );
        r.append_text(b"x");
        r.evict_text(b"x");
        assert!(r.seeds().is_empty());
    }
    #[test]
    fn split_screen_switches_and_boundary_order() {
        let mut r = GraphicsReplay::new();
        r.event(image(1, 1), SIZE).unwrap();
        r.append_text(b"\x1b[?104");
        r.append_text(b"9h");
        r.event(image(2, 2), SIZE).unwrap();
        r.append_text(b"x\x1b[?1049l");
        r.evict_text(b"\x1b[?1049hx\x1b[?1049l");
        let seeds = r.seeds();
        assert_eq!(seeds.len(), 2);
        assert!(matches!(&seeds[1], DaemonMsg::Image(b) if b[57] & 0x0c == 0x08));
        r.append_text(b"\x1b[?1049h");
        r.evict_text(b"\x1b[?1049h");
        assert_eq!(r.seeds().len(), 1);
    }
    #[test]
    fn prelude_and_selective_delete_preserve_other_uploads() {
        let mut r = GraphicsReplay::with_head_prelude(b"\x1b[?1049h");
        r.event(image(1, 5), SIZE).unwrap();
        r.event(image(2, 5), SIZE).unwrap();
        r.append_text(b"x");
        r.event(delete(b'P', 1, 5), SIZE).unwrap();
        r.evict_text(b"x");
        assert_eq!(r.seeds().len(), 2);
        let events = r.events();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[1].2, DaemonMsg::DeleteImage(b) if ImageDelete::decode(b).unwrap().id == 1)
        );
        r.append_text(b"y");
        r.evict_text(b"y");
        assert_eq!(r.seeds().len(), 1);
    }
    #[test]
    fn lowercase_delete_keeps_upload_for_future_placement() {
        let mut r = GraphicsReplay::new();
        r.event(image(3, 8), SIZE).unwrap();
        r.event(delete(b'p', 3, 8), SIZE).unwrap();
        r.append_text(b"x");
        r.event(delete(b'P', 3, 8), SIZE).unwrap();
        r.evict_text(b"x");
        assert_eq!(r.seeds().len(), 1);
        assert_eq!(r.events().len(), 1);
    }
    #[test]
    fn collapse_at_empty_boundary_preserves_delete_semantics() {
        let mut r = GraphicsReplay::new();
        r.append_text(b"a");
        r.event(image(9, 3), SIZE).unwrap();
        assert!(!r.fold_oldest_at_boundary());
        r.evict_text(b"a");
        assert_eq!(r.head_position(), 1);
        assert!(r.fold_oldest_at_boundary());
        assert_eq!(r.seeds().len(), 1);
        assert!(r.events().is_empty());
        r.event(delete(b'P', 0, 3), SIZE).unwrap();
        let events = r.events();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[1].2, DaemonMsg::DeleteImage(b) if ImageDelete::decode(b).unwrap().id == 9)
        );
    }

    #[test]
    fn boundary_preserves_old_id_until_ordered_delete_and_replacement() {
        let mut r = GraphicsReplay::new();
        let DaemonMsg::Image(mut newer) = image(7, 1) else {
            unreachable!()
        };
        *newer.last_mut().unwrap() = 9;
        r.event(image(7, 1), SIZE).unwrap();
        r.append_text(b"x");
        r.event(delete(b'A', 0, 0), SIZE).unwrap();
        r.event(DaemonMsg::Image(newer.clone()), SIZE).unwrap();
        r.evict_text(b"x");
        let DaemonMsg::Image(seed) = &r.seeds()[0] else {
            panic!()
        };
        assert_eq!(seed.last(), Some(&4));
        let events = r.events();
        assert!(
            matches!(&events[0].2, DaemonMsg::DeleteImage(bytes) if ImageDelete::decode(bytes).unwrap().target == b'A')
        );
        assert!(matches!(&events[1].2, DaemonMsg::Image(bytes) if bytes == &newer));
    }

    #[test]
    fn only_consecutive_deletes_at_the_same_position_are_coalesced() {
        let mut r = GraphicsReplay::new();
        r.event(delete(b'i', 7, 0), SIZE).unwrap();
        r.event(delete(b'i', 7, 0), SIZE).unwrap();
        assert_eq!(r.events().len(), 1);

        // A new image between deletes makes the second delete meaningful.
        r.event(image(7, 1), SIZE).unwrap();
        r.event(delete(b'i', 7, 0), SIZE).unwrap();
        assert_eq!(r.events().len(), 3);

        // Text may change terminal state, so retain a later delete as well.
        r.append_text(b"x");
        r.event(delete(b'i', 7, 0), SIZE).unwrap();
        assert_eq!(r.events().len(), 4);
    }

    #[test]
    fn live_snapshot_tracks_geometry_screens_deletes_and_anonymous() {
        let mut r = GraphicsReplay::new();
        r.resize(SIZE);
        r.append_text(b"\x1b[4;9H");
        let DaemonMsg::Image(frame) = image(7, 3) else {
            unreachable!()
        };
        let mut img = Image::decode_frame(&frame).unwrap();
        img.src_x = 2;
        img.cols = 4;
        r.event(DaemonMsg::Image(img.encode_frame()), SIZE).unwrap();
        r.append_text(b"\x1b[?1049h\x1b[2;5H");
        r.event(image(0, 0), SIZE).unwrap();
        r.append_text(b"\x1b[?1049l");
        let snapshot = r.snapshot();
        assert!(matches!(snapshot.first(), Some(DaemonMsg::GraphicsReset)));
        assert!(matches!(snapshot.last(), Some(DaemonMsg::GraphicsEnd)));
        assert!(snapshot.iter().any(|m| matches!(m, DaemonMsg::GraphicsAnchor {alt: false, row: 3, col: 8, image: false, frame} if Placement::decode_frame(frame).is_some_and(|p| p.src_x == 2 && p.cols == 4))));
        assert!(snapshot.iter().any(|m| matches!(m, DaemonMsg::GraphicsAnchor {alt: true, row: 1, col: 4, image: true, frame} if Image::decode_frame(frame).is_some_and(|p| p.id == 0))));
        r.event(delete(b'A', 0, 0), SIZE).unwrap();
        let snapshot = r.snapshot();
        assert!(
            !snapshot
                .iter()
                .any(|m| matches!(m, DaemonMsg::GraphicsAnchor { alt: false, .. }))
        );
        assert!(
            snapshot
                .iter()
                .any(|m| matches!(m, DaemonMsg::GraphicsAnchor { alt: true, .. }))
        );
        r.append_text(b"\x1b[?1049h");
        assert!(matches!(
            r.snapshot().as_slice(),
            [DaemonMsg::GraphicsReset, DaemonMsg::GraphicsEnd]
        ));
    }

    #[test]
    fn primary_scroll_before_alternate_entry_in_same_chunk() {
        let mut r = GraphicsReplay::new();
        r.resize(WinSize { rows: 3, ..SIZE });
        r.event(image(7, 1), SIZE).unwrap();
        r.append_text(b"\r\n\r\n\r\n\x1b[?1049h");
        assert!(r.snapshot().iter().any(|m| matches!(
            m,
            DaemonMsg::GraphicsAnchor {
                alt: false,
                row: -1,
                col: 0,
                ..
            }
        )));
    }

    #[test]
    fn snapshot_scroll_and_replacement_are_anchored() {
        let mut r = GraphicsReplay::new();
        r.resize(WinSize { rows: 3, ..SIZE });
        r.event(image(7, 1), SIZE).unwrap();
        r.append_text(b"\r\n\r\n\r\n");
        assert!(r.snapshot().iter().any(|m| matches!(
            m,
            DaemonMsg::GraphicsAnchor {
                row: -1,
                col: 0,
                ..
            }
        )));
        r.append_text(b"\x1b[2;6H");
        r.event(image(7, 2), SIZE).unwrap();
        let anchors: Vec<_> = r
            .snapshot()
            .into_iter()
            .filter(|m| matches!(m, DaemonMsg::GraphicsAnchor { .. }))
            .collect();
        assert_eq!(anchors.len(), 1);
        assert!(matches!(
            &anchors[0],
            DaemonMsg::GraphicsAnchor { row: 1, col: 5, .. }
        ));
    }

    #[test]
    fn capacity_rejects_without_moving_events() {
        let mut r = GraphicsReplay::new();
        for id in 0..MAX_EVENTS {
            r.event(delete(b'i', id as u32 + 1, 0), SIZE).unwrap();
        }
        r.append_text(b"x");
        assert!(r.event(image(2, 0), SIZE).is_err());
        assert!(r.events().iter().all(|e| e.0 == 0));
        r.evict_text(b"x");
        assert!(r.event(image(2, 0), SIZE).is_ok());
        assert_eq!(r.events()[0].0, 1);
    }
}
