//! Hands the pictures of the monitor and of the indicators to the hook, which draws it inside the game (`latch-hook/src/monitor.rs`).
//!
//! The hook may be loaded after `open`: `state` signals until it takes the picture. It also tells
//! whether the hook really draws, so that the caller can use the window instead.

use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::fence;
use std::time::{Duration, Instant};

use latch_hook::{
    MONITOR_PICTURES, MONITOR_PIXEL_BYTES, MONITOR_VERSION, MonitorHeader, monitor_event_name,
    monitor_name,
};
use windows::Win32::Foundation::{CloseHandle, E_INVALIDARG, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    EVENT_MODIFY_STATE, GetCurrentProcessId, OpenEventW, SetEvent,
};
use windows::core::{Error, HSTRING, Result};

use super::draw::Placed;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedState {
    /// Nothing is to be shown.
    Hidden,
    /// Frames with the picture were presented since the last call.
    Drawing,
    /// None were, for this long: the hook is not there, the game presents nothing or cannot be
    /// drawn into.
    Silent(Duration),
    /// The same, and the hook reported this code.
    Failed(u32),
}

/// For one game. Dropping it takes the picture away.
pub struct Feed {
    mapping: HANDLE,
    header: *mut MonitorHeader,
    /// Made by the hook.
    event: Option<HANDLE>,
    event_name: HSTRING,
    draws: u64,
    /// Since when no frame has been drawn; `None` while hidden.
    since: Option<Instant>,
}

impl Feed {
    pub fn open(pid: u32) -> Result<Self> {
        let bytes = size_of::<MonitorHeader>() + MONITOR_PIXEL_BYTES;
        unsafe {
            let mapping = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                bytes as u32,
                &HSTRING::from(monitor_name(pid)),
            )?;
            let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, bytes);
            if view.Value.is_null() {
                let error = Error::from_thread();
                let _ = CloseHandle(mapping);
                return Err(error);
            }
            let header = view.Value.cast::<MonitorHeader>();
            // The hook looks at these only after a signal.
            (&raw mut (*header).version).write_volatile(MONITOR_VERSION);
            (&raw mut (*header).owner).write_volatile(GetCurrentProcessId());
            let feed = Self {
                mapping,
                header,
                event: None,
                event_name: HSTRING::from(monitor_event_name(pid)),
                draws: (*header).draws.load(Relaxed),
                since: None,
            };
            // An engine that ended while it wrote left an odd number.
            let sequence = feed.header().sequence.load(Relaxed);
            feed.header()
                .sequence
                .store(sequence.next_multiple_of(2), Relaxed);
            feed.set_invisible();
            feed.header().error.store(0, Relaxed);
            Ok(feed)
        }
    }

    /// One picture or two; together they must fit `MONITOR_PIXEL_BYTES`.
    pub fn show(&mut self, parts: &[Placed]) -> Result<()> {
        let whole = |part: &Placed| {
            let picture = &part.picture;
            let bytes = picture.width as usize * picture.height as usize * 4;
            bytes > 0 && bytes == picture.pixels.len()
        };
        let bytes: usize = parts.iter().map(|part| part.picture.pixels.len()).sum();
        if !(1..=MONITOR_PICTURES).contains(&parts.len())
            || !parts.iter().all(whole)
            || bytes > MONITOR_PIXEL_BYTES
        {
            return Err(E_INVALIDARG.into());
        }
        let header = self.header();
        header.sequence.fetch_add(1, AcqRel);
        fence(Release);
        // The pixels follow the header.
        let mut place = unsafe { self.header.add(1).cast::<u8>() };
        for (index, slot) in header.pictures.iter().enumerate() {
            let Some(part) = parts.get(index) else {
                slot.visible.store(0, Relaxed);
                continue;
            };
            let (picture, bytes) = (&part.picture, part.picture.pixels.len());
            // Only this process writes them.
            let there = unsafe { std::slice::from_raw_parts(place, bytes) };
            let same = slot.width.load(Relaxed) == picture.width
                && slot.height.load(Relaxed) == picture.height
                && there == picture.pixels;
            if !same {
                slot.change.fetch_add(1, Relaxed);
                unsafe { std::ptr::copy_nonoverlapping(picture.pixels.as_ptr(), place, bytes) };
            }
            slot.x.store(part.x, Relaxed);
            slot.y.store(part.y, Relaxed);
            slot.width.store(picture.width, Relaxed);
            slot.height.store(picture.height, Relaxed);
            slot.visible.store(1, Relaxed);
            place = unsafe { place.add(bytes) };
        }
        header.sequence.fetch_add(1, Release);
        if self.since.is_none() {
            header.error.store(0, Relaxed);
            self.draws = header.draws.load(Relaxed);
            self.since = Some(Instant::now());
        }
        self.signal();
        Ok(())
    }

    /// How a game in HDR is to be drawn into. `white_nits`: SDR white of its display, 0 = not in HDR.
    /// `hdr10`: its 10-bit pictures are HDR10, which the hook cannot find out.
    pub fn set_light(&mut self, white_nits: u32, hdr10: bool) {
        let header = self.header();
        let white = header.white_nits.swap(white_nits, Relaxed);
        let ten_bit = header.hdr10.swap(hdr10.into(), Relaxed);
        if (white, ten_bit) != (white_nits, hdr10.into()) && self.since.is_some() {
            self.signal();
        }
    }

    pub fn hide(&mut self) {
        if self.since.take().is_some() {
            self.set_invisible();
            self.signal();
        }
    }

    fn set_invisible(&self) {
        for slot in &self.header().pictures {
            slot.visible.store(0, Release);
        }
    }

    /// The game is in front again: what it did not present in the background does not count.
    pub fn wait_again(&mut self) {
        if self.since.is_some() {
            self.since = Some(Instant::now());
        }
    }

    /// Ask regularly while a picture is shown, a few times a second at most.
    pub fn state(&mut self) -> FeedState {
        let Some(since) = self.since else {
            return FeedState::Hidden;
        };
        let draws = self.header().draws.load(Relaxed);
        if draws != self.draws {
            self.draws = draws;
            self.since = Some(Instant::now());
            self.header().error.store(0, Relaxed);
            return FeedState::Drawing;
        }
        // The hook may have come, or missed a picture that was changing.
        self.signal();
        match self.header().error.load(Acquire) {
            0 => FeedState::Silent(since.elapsed()),
            code => FeedState::Failed(code),
        }
    }

    fn header(&self) -> &MonitorHeader {
        // Mapped until `drop`.
        unsafe { &*self.header }
    }

    fn signal(&mut self) {
        unsafe {
            if self.event.is_none() {
                self.event = OpenEventW(EVENT_MODIFY_STATE, false, &self.event_name).ok();
            }
            if let Some(event) = self.event {
                let _ = SetEvent(event);
            }
        }
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.hide();
        unsafe {
            if let Some(event) = self.event {
                let _ = CloseHandle(event);
            }
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.header.cast(),
            });
            let _ = CloseHandle(self.mapping);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::values::Picture;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    #[test]
    fn the_hook_gets_the_picture_and_its_drawing_is_noticed() {
        // No process has an odd number.
        let pid = std::process::id() | 1;
        let mut feed = Feed::open(pid).unwrap();
        assert_eq!(feed.state(), FeedState::Hidden);
        let part = Placed {
            picture: Picture {
                width: 2,
                height: 1,
                pixels: (1..=8).collect(),
            },
            x: 16,
            y: 20,
        };
        let parts = std::slice::from_ref(&part);
        feed.show(parts).unwrap();
        assert!(matches!(feed.state(), FeedState::Silent(_)));

        // The hook comes later.
        let name = HSTRING::from(monitor_event_name(pid));
        let event = unsafe { CreateEventW(None, false, false, &name).unwrap() };
        feed.state();
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
        let header = feed.header();
        assert_eq!(header.sequence.load(Relaxed) % 2, 0);
        let [first, second] = &header.pictures;
        assert_eq!(first.visible.load(Relaxed), 1);
        assert_eq!(second.visible.load(Relaxed), 0);
        assert_eq!((first.x.load(Relaxed), first.y.load(Relaxed)), (16, 20));
        let pixels = unsafe { std::slice::from_raw_parts(feed.header.add(1).cast::<u8>(), 8) };
        assert_eq!(pixels, part.picture.pixels);

        feed.set_light(240, true);
        assert_eq!(unsafe { WaitForSingleObject(event, 0) }, WAIT_OBJECT_0);
        assert_eq!(feed.header().white_nits.load(Relaxed), 240);

        feed.header().error.store(7, Relaxed);
        assert_eq!(feed.state(), FeedState::Failed(7));
        feed.header().draws.fetch_add(1, Relaxed);
        assert_eq!(feed.state(), FeedState::Drawing);
        assert!(matches!(feed.state(), FeedState::Silent(_)));

        feed.hide();
        assert_eq!(feed.state(), FeedState::Hidden);
        assert_eq!(feed.header().pictures[0].visible.load(Relaxed), 0);
        unsafe { CloseHandle(event).unwrap() };
    }

    fn filled(width: u32, height: u32, value: u8) -> Placed {
        Placed {
            picture: Picture {
                width,
                height,
                pixels: vec![value; (width * height * 4) as usize],
            },
            x: 0,
            y: 0,
        }
    }

    #[test]
    fn a_change_is_marked_in_its_own_picture() {
        let mut feed = Feed::open(std::process::id() | 5 << 20).unwrap();
        let changes = |feed: &Feed| {
            let pictures = &feed.header().pictures;
            [&pictures[0], &pictures[1]].map(|slot| slot.change.load(Relaxed))
        };
        let (monitor, clock) = (filled(4, 2, 1), filled(2, 2, 2));
        feed.show(&[monitor.clone(), clock.clone()]).unwrap();
        let [first, second] = changes(&feed);
        let pixels = unsafe { std::slice::from_raw_parts(feed.header.add(1).cast::<u8>(), 48) };
        assert_eq!((pixels[31], pixels[32], pixels[47]), (1, 2, 2));
        feed.show(&[monitor.clone(), filled(2, 2, 3)]).unwrap();
        assert_eq!(changes(&feed), [first, second + 1]);
        feed.show(&[Placed { x: 9, ..monitor }, filled(2, 2, 3)])
            .unwrap();
        assert_eq!(changes(&feed), [first, second + 1]);
        feed.show(&[clock]).unwrap();
        assert_eq!(changes(&feed), [first + 1, second + 1]);
        assert_eq!(feed.header().pictures[1].visible.load(Relaxed), 0);

        assert!(feed.show(&[]).is_err());
        let large = filled(1024, 1025, 0);
        assert!(feed.show(&[large.clone(), large]).is_err());
    }

    #[test]
    fn a_picture_that_does_not_fit_is_refused() {
        let mut feed = Feed::open(std::process::id() | 3).unwrap();
        for (width, height, bytes) in [(0, 0, 0), (2, 2, 15), (4096, 2048, 4096 * 2048 * 4)] {
            let part = Placed {
                picture: Picture {
                    width,
                    height,
                    pixels: vec![0; bytes],
                },
                x: 0,
                y: 0,
            };
            assert!(feed.show(&[part]).is_err());
        }
        assert_eq!(feed.state(), FeedState::Hidden);
    }
}
