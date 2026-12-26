use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewport::WpViewport;
use smithay_client_toolkit::{registry::SimpleGlobal, shm::raw::RawPool};
use wayland_client::protocol::wl_buffer::{self, WlBuffer};
use wayland_client::protocol::{wl_shm, wl_shm_pool::WlShmPool};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};

use crate::graphics::image::{self, Bitmap};

use super::{WaylandState, surface::OpenWindow};

/*
 * a picture the compositor draws, in shared memory every window showing the file
 * takes its own buffer from. the compositor copies it, so a buffer goes once it's
 * released, and the memory and the compositor's mapping of it with the last one
 */
struct Pixels {
    pool: WlShmPool,
    width: i32,
    height: i32,
    stride: i32,
}

// one window's only, as the release of a buffer several windows show can't be counted on
struct PictureBuffer {
    buffer: WlBuffer,
    _pixels: Rc<Pixels>,
}

// tells the release of a picture's buffer from a solid one's, which is kept
pub struct Released;

// the picture a window shows, and the size it was cut for
pub struct ShownPicture {
    path: PathBuf,
    width: u32,
    height: u32,
    picture_size: (i32, i32),
    buffer: Option<PictureBuffer>,
}

impl Pixels {
    fn buffer(self: &Rc<Self>, qh: &QueueHandle<WaylandState>) -> PictureBuffer {
        let buffer = self.pool.create_buffer(
            0,
            self.width,
            self.height,
            self.stride,
            wl_shm::Format::Argb8888,
            qh,
            Released,
        );

        PictureBuffer {
            buffer,
            _pixels: Rc::clone(self),
        }
    }
}

impl Drop for Pixels {
    fn drop(&mut self) {
        self.pool.destroy();
    }
}

impl Drop for PictureBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
    }
}

// every window draws on the main thread. the pixels go once no window has a buffer of them
thread_local! {
    static PICTURES: RefCell<HashMap<PathBuf, Weak<Pixels>>> = RefCell::new(HashMap::new());

    // the file the window running its view shows, see while_showing
    static SHOWING: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

// the file's pixels while another window still has a buffer of them
fn cached(path: &Path) -> Option<Rc<Pixels>> {
    PICTURES.with_borrow(|pictures| pictures.get(path).and_then(Weak::upgrade))
}

// a window that shows its file already keeps it after the buffer is gone, so its view doesn't decode it again
pub(crate) fn while_showing<T>(shown: Option<&ShownPicture>, view: impl FnOnce() -> T) -> T {
    SHOWING.set(shown.map(|shown| shown.path.clone()));

    let result = view();

    SHOWING.set(None);

    result
}

// called from the view: starts decoding unless this window shows the file or its pixels are still there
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
                    shown.picture_size,
                );

                (shown.width, shown.height) = (self.width, self.height);
            }

            // the input area the frame set takes effect with a commit
            self.role.wl_surface().commit();

            return true;
        }

        let pixels = match cached(path) {
            Some(pixels) => pixels,
            None => {
                let Some(bitmap) = image::load(path, None, 0) else {
                    return false;
                };

                let Some(pixels) = self.make_pixels(&bitmap) else {
                    return false;
                };

                let pixels = Rc::new(pixels);

                PICTURES.with_borrow_mut(|pictures| {
                    pictures.retain(|_, pixels| pixels.strong_count() > 0);
                    pictures.insert(path.to_path_buf(), Rc::downgrade(&pixels));
                });

                image::forget(&bitmap);

                pixels
            }
        };

        let picture_size = (pixels.width, pixels.height);

        crop(&fractional.viewport, self.width, self.height, picture_size);

        // the gpu lets go of the window first, see Gpu::hand_over
        self.gpu.hand_over();

        let picture = pixels.buffer(&self.qh);
        let surface = self.role.wl_surface();

        surface.attach(Some(&picture.buffer), 0, 0);
        surface.damage_buffer(0, 0, pixels.width, pixels.height);
        surface.commit();

        let shown = ShownPicture {
            path: path.to_path_buf(),
            width: self.width,
            height: self.height,
            picture_size,
            buffer: Some(picture),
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
    fn make_pixels(&self, bitmap: &Bitmap) -> Option<Pixels> {
        let (width, height) = (bitmap.width(), bitmap.height());

        let stride = width.checked_mul(4)?;
        let size = usize::try_from(stride)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?;

        let shm = SimpleGlobal::<wl_shm::WlShm, 1>::from_bound(self.shm.clone());

        let mut memory = RawPool::new(size, &shm).ok()?;

        // argb8888 lies in memory as little endian, so blue comes first
        let pixels = memory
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

        // a pool of its own, as sctk's keeps the memory mapped here for as long as it lives
        let pool = self
            .shm
            .create_pool(memory.as_fd(), i32::try_from(size).ok()?, &self.qh, ());

        Some(Pixels {
            pool,
            width: i32::try_from(width).ok()?,
            height: i32::try_from(height).ok()?,
            stride: i32::try_from(stride).ok()?,
        })
    }
}

// the part of the picture that covers the window, cut evenly off the longer side
fn crop(viewport: &WpViewport, width: u32, height: u32, picture: (i32, i32)) {
    let (window_width, window_height) = (f64::from(width), f64::from(height));
    let (picture_width, picture_height) = (f64::from(picture.0), f64::from(picture.1));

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

delegate_noop!(WaylandState: WlShmPool);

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

        for shown in state
            .windows
            .iter_mut()
            .filter_map(|window| window.picture.as_mut())
        {
            shown.buffer.take_if(|picture| picture.buffer == *buffer);
        }
    }
}
