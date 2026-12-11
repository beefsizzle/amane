use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewport::WpViewport;
use smithay_client_toolkit::{registry::SimpleGlobal, shm::raw::RawPool};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::wl_shm;
use wayland_client::{Connection, Dispatch, QueueHandle};

use crate::graphics::image::{self, Bitmap};

use super::{WaylandState, surface::OpenWindow};

/*
 * pictures the compositor draws from one shared-memory buffer per file. the
 * compositor copies it, so the buffer goes once every commit of it is released,
 * and with it the compositor's mapping of the memory
 */
pub struct PictureBuffer {
    buffer: RefCell<Option<WlBuffer>>,
    width: u32,
    height: u32,
    unreleased: Cell<u32>,
}

// tells the release of a picture's buffer from a solid one's, which is kept
pub struct Released;

// the picture a window shows, and the size it was cut for
pub struct ShownPicture {
    path: PathBuf,
    width: u32,
    height: u32,
    picture: Rc<PictureBuffer>,
}

impl PictureBuffer {
    fn let_go(&self) {
        if let Some(buffer) = self.buffer.take() {
            buffer.destroy();
        }
    }
}

impl Drop for PictureBuffer {
    fn drop(&mut self) {
        self.let_go();
    }
}

// every window draws on the main thread. a buffer goes once released or once no window holds it
thread_local! {
    static PICTURES: RefCell<HashMap<PathBuf, Weak<PictureBuffer>>> = RefCell::new(HashMap::new());

    // the file the window running its view shows, see while_showing
    static SHOWING: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

// a buffer for the file that another window can attach too
fn cached(path: &Path) -> Option<Rc<PictureBuffer>> {
    PICTURES.with(|pictures| {
        pictures
            .borrow()
            .get(path)
            .and_then(Weak::upgrade)
            .filter(|picture| picture.buffer.borrow().is_some())
    })
}

// a window that shows its file already keeps it after the buffer is gone, so its view doesn't decode it again
pub(crate) fn while_showing<T>(shown: Option<&ShownPicture>, view: impl FnOnce() -> T) -> T {
    SHOWING.set(shown.map(|shown| shown.path.clone()));

    let result = view();

    SHOWING.set(None);

    result
}

// called from the view: starts decoding unless this window shows the file or another's buffer is still there
pub(crate) fn want(path: &Path) {
    let shown = SHOWING.with_borrow(|showing| showing.as_deref() == Some(path));

    if !shown && cached(path).is_none() {
        let _ = image::load(path, None, 0);
    }
}

impl OpenWindow {
    // false while the file decodes or without a viewport, and the gpu draws the children instead
    pub fn present_picture(&mut self, path: &Path) -> bool {
        let Some(fractional) = &self.fractional else {
            return false;
        };

        // the compositor has the picture already, and only a new size changes what it shows
        if let Some(shown) = &mut self.picture
            && shown.path == path
        {
            if (shown.width, shown.height) != (self.width, self.height) {
                crop(
                    &fractional.viewport,
                    self.width,
                    self.height,
                    &shown.picture,
                );

                (shown.width, shown.height) = (self.width, self.height);
            }

            // the input area the frame set takes effect with a commit
            self.role.wl_surface().commit();

            return true;
        }

        let picture = match cached(path) {
            Some(picture) => picture,
            None => {
                let Some(bitmap) = image::load(path, None, 0) else {
                    return false;
                };

                let Some(picture) = self.make_picture(&bitmap) else {
                    return false;
                };

                let picture = Rc::new(picture);

                PICTURES.with(|pictures| {
                    let mut pictures = pictures.borrow_mut();

                    pictures.retain(|_, picture| picture.strong_count() > 0);
                    pictures.insert(path.to_path_buf(), Rc::downgrade(&picture));
                });

                image::forget(&bitmap);

                picture
            }
        };

        let Some(buffer) = picture.buffer.borrow().clone() else {
            return false;
        };

        crop(&fractional.viewport, self.width, self.height, &picture);

        // the gpu lets go of the window first, see Gpu::hand_over
        self.gpu.hand_over();

        let surface = self.role.wl_surface();

        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, picture.width as i32, picture.height as i32);
        surface.commit();

        picture.unreleased.set(picture.unreleased.get() + 1);

        let shown = ShownPicture {
            path: path.to_path_buf(),
            width: self.width,
            height: self.height,
            picture,
        };

        // the one shown before goes once the new one is committed, so the window never shows nothing
        let old = self.picture.replace(shown);

        drop(old);

        true
    }

    // back to the gpu: the viewport stops cropping, the picture goes after that frame
    pub fn leave_picture(&mut self) -> Option<ShownPicture> {
        let old = self.picture.take()?;

        if let Some(fractional) = &self.fractional {
            fractional.viewport.set_source(-1.0, -1.0, -1.0, -1.0);
        }

        Some(old)
    }

    // the pixels as premultiplied argb in shared memory, the format every compositor reads
    fn make_picture(&self, bitmap: &Bitmap) -> Option<PictureBuffer> {
        let (width, height) = (bitmap.width(), bitmap.height());

        let stride = width.checked_mul(4)?;
        let size = usize::try_from(stride)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?;

        let shm = SimpleGlobal::<wl_shm::WlShm, 1>::from_bound(self.shm.clone());

        let mut pool = RawPool::new(size, &shm).ok()?;

        // argb8888 lies in memory as little endian, so blue comes first
        let pixels = pool
            .mmap()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(bitmap.pixels.as_chunks::<4>().0);

        // an opaque picture is the same premultiplied, so only its channels swap
        if bitmap
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|pixel| pixel[3] == 255)
        {
            for (into, pixel) in pixels {
                *into = [pixel[2], pixel[1], pixel[0], 255];
            }
        } else {
            for (into, pixel) in pixels {
                let alpha = u16::from(pixel[3]);
                let premultiply = |value: u8| ((u16::from(value) * alpha + 127) / 255) as u8;

                into.copy_from_slice(&[
                    premultiply(pixel[2]),
                    premultiply(pixel[1]),
                    premultiply(pixel[0]),
                    pixel[3],
                ]);
            }
        }

        // the buffer outlives its pool, the compositor keeps the memory until the buffer goes
        let buffer = pool.create_buffer(
            0,
            i32::try_from(width).ok()?,
            i32::try_from(height).ok()?,
            i32::try_from(stride).ok()?,
            wl_shm::Format::Argb8888,
            Released,
            &self.qh,
        );

        Some(PictureBuffer {
            buffer: RefCell::new(Some(buffer)),
            width,
            height,
            unreleased: Cell::new(0),
        })
    }
}

// the part of the picture that covers the window, cut evenly off the longer side
fn crop(viewport: &WpViewport, width: u32, height: u32, picture: &PictureBuffer) {
    let (window_width, window_height) = (f64::from(width), f64::from(height));
    let (picture_width, picture_height) = (f64::from(picture.width), f64::from(picture.height));

    let scale = (window_width / picture_width).max(window_height / picture_height);
    let (source_width, source_height) = (window_width / scale, window_height / scale);

    viewport.set_source(
        (picture_width - source_width) / 2.0,
        (picture_height - source_height) / 2.0,
        source_width,
        source_height,
    );

    viewport.set_destination(width as i32, height as i32);
}

// each commit counts, so a buffer two windows show goes once both are released
impl Dispatch<WlBuffer, Released> for WaylandState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &Released,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if !matches!(event, wl_buffer::Event::Release) {
            return;
        }

        let picture = state.windows.iter().find_map(|window| {
            let shown = window.picture.as_ref()?;

            (shown.picture.buffer.borrow().as_ref() == Some(buffer))
                .then(|| Rc::clone(&shown.picture))
        });

        let Some(picture) = picture else {
            return;
        };

        let unreleased = picture.unreleased.get().saturating_sub(1);

        picture.unreleased.set(unreleased);

        if unreleased == 0 {
            picture.let_go();
        }
    }
}
