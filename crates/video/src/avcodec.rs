//! FFmpeg's libavcodec, as far as H.264 needs it, loaded when it is needed.
//!
//! Nothing of FFmpeg is in the program, and nothing is needed to build it. Used
//! are functions that are the same from FFmpeg 4 to 9, and of two of its
//! structures the fields at their start, which are in the same place in all of
//! them (checked against the headers of each).

use crate::Wrong;
use crate::h264::Shape;
use libc::{c_char, c_int, c_void};
use std::ffi::CStr;
use std::ptr::{NonNull, null, null_mut};
use std::sync::OnceLock;

/// FFmpeg 9, 8, 7, 6, 5 and 4. Another one may have its fields elsewhere.
const NAMES: [&CStr; 6] = [
    c"libavcodec.so.63",
    c"libavcodec.so.62",
    c"libavcodec.so.61",
    c"libavcodec.so.60",
    c"libavcodec.so.59",
    c"libavcodec.so.58",
];
const H264: c_int = 27;
const QUIET: c_int = -8;
const AGAIN: c_int = -libc::EAGAIN;
const END: c_int = -0x2046_4f45; // "EOF "
/// Full and video range, both 4:2:0 in three planes.
const PLANES: [c_int; 2] = [0, 12];
/// Two decode 1080p60 on a slow computer too; each more takes its own pictures.
const THREADS: i64 = 2;

/// The start of an `AVPacket`.
#[repr(C)]
struct Packet {
    buffer: *mut c_void,
    pts: i64,
    dts: i64,
    data: *const u8,
    size: c_int,
}

/// The start of an `AVFrame`. What is between `format` and `pts` has changed,
/// but not in size.
#[repr(C)]
struct Head {
    data: [*const u8; 8],
    stride: [c_int; 8],
    _extended: *mut c_void,
    width: c_int,
    height: c_int,
    _samples: c_int,
    format: c_int,
    _between: [u32; 4],
    pts: i64,
}

macro_rules! library {
    ($($name:ident: fn($($what:ty),*) $(-> $back:ty)?;)*) => {
        struct Library {
            /// Its decoder for H.264.
            codec: *const c_void,
            $($name: unsafe extern "C" fn($($what),*) $(-> $back)?,)*
        }

        impl Library {
            /// # Safety
            /// `library` is a libavcodec of those in [`NAMES`].
            unsafe fn of(library: *mut c_void) -> Option<Self> {
                $(let $name = {
                    // libavutil's too: libavcodec needs it, so it is found through it.
                    let found = unsafe { libc::dlsym(library, concat!(stringify!($name), "\0").as_ptr().cast()) };
                    if found.is_null() {
                        return None;
                    }
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($what),*) $(-> $back)?>(found) }
                };)*
                Some(Self { codec: null(), $($name,)* })
            }
        }
    };
}

library! {
    av_log_set_level: fn(c_int);
    avcodec_find_decoder: fn(c_int) -> *const c_void;
    avcodec_alloc_context3: fn(*const c_void) -> *mut c_void;
    avcodec_free_context: fn(*mut *mut c_void);
    avcodec_open2: fn(*mut c_void, *const c_void, *mut c_void) -> c_int;
    avcodec_send_packet: fn(*mut c_void, *const Packet) -> c_int;
    avcodec_receive_frame: fn(*mut c_void, *mut Head) -> c_int;
    avcodec_flush_buffers: fn(*mut c_void);
    av_opt_set_int: fn(*mut c_void, *const c_char, i64, c_int) -> c_int;
    av_packet_alloc: fn() -> *mut Packet;
    av_packet_free: fn(*mut *mut Packet);
    av_frame_alloc: fn() -> *mut Head;
    av_frame_free: fn(*mut *mut Head);
}

// SAFETY: functions and FFmpeg's own constant list of decoders.
unsafe impl Send for Library {}
unsafe impl Sync for Library {}

/// By its name only: the system says where its libraries are. It stays loaded.
fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    let load = || {
        NAMES.iter().find_map(|name| {
            // SAFETY: a name with an end, and a library of that name is FFmpeg's.
            let library = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
            let library = NonNull::new(library)?;
            let mut library = unsafe { Library::of(library.as_ptr()) }?;
            library.codec = unsafe { (library.avcodec_find_decoder)(H264) };
            // What is wrong with a file is for the plugin, not for the terminal.
            unsafe { (library.av_log_set_level)(QUIET) };
            (!library.codec.is_null()).then_some(library)
        })
    };
    LIBRARY.get_or_init(load).as_ref()
}

pub struct Decoder {
    library: &'static Library,
    context: *mut c_void,
    packet: *mut Packet,
    shape: Shape,
}

// SAFETY: FFmpeg's contexts may move between threads.
unsafe impl Send for Decoder {}

/// What [`Decoder::take`] has.
pub enum Taken {
    Picture(Picture),
    /// It needs more.
    Nothing,
    End,
}

impl Decoder {
    pub fn open(shape: Shape) -> Result<Self, Wrong> {
        let library = library().ok_or(Wrong::NoDecoder)?;
        // SAFETY: FFmpeg's functions as its headers say; each result is checked.
        unsafe {
            let context = (library.avcodec_alloc_context3)(library.codec);
            let packet = (library.av_packet_alloc)();
            let mut own = Self { library, context, packet, shape };
            if own.context.is_null() || own.packet.is_null() {
                return Err(Wrong::Read("no memory for a decoder".into()));
            }
            // With the room it leaves at the sides.
            let most = i64::from(shape.width + 128) * i64::from(shape.height + 64);
            own.set(c"max_pixels", most);
            own.set(c"threads", THREADS);
            // One that is there by name only, as Fedora's, doesn't open.
            if (library.avcodec_open2)(own.context, library.codec, null_mut()) < 0 {
                return Err(Wrong::NoDecoder);
            }
            Ok(own)
        }
    }

    unsafe fn set(&mut self, name: &CStr, value: i64) {
        // An option it doesn't have is none it needs.
        unsafe { (self.library.av_opt_set_int)(self.context, name.as_ptr(), value, 0) };
    }

    /// Gives it a piece with start codes, or the end. `false` if it makes nothing
    /// of it. What it has is to be taken first.
    pub fn give(&mut self, piece: Option<(&[u8], i64)>) -> bool {
        let Some((data, at)) = piece else {
            // SAFETY: nothing is the end.
            return unsafe { (self.library.avcodec_send_packet)(self.context, null()) } >= 0;
        };
        let Ok(size) = c_int::try_from(data.len()) else { return false };
        // SAFETY: the packet is ours. It has no buffer of its own, so the decoder
        // copies what it points to, and it points to nothing afterwards.
        unsafe {
            (*self.packet).pts = at;
            (*self.packet).data = data.as_ptr();
            (*self.packet).size = size;
            let done = (self.library.avcodec_send_packet)(self.context, self.packet);
            (*self.packet).data = null();
            (*self.packet).size = 0;
            done >= 0
        }
    }

    pub fn take(&mut self) -> Result<Taken, Wrong> {
        // SAFETY: as in `open`.
        unsafe {
            let mut frame = Picture { library: self.library, frame: (self.library.av_frame_alloc)() };
            if frame.frame.is_null() {
                return Err(Wrong::Read("no memory for a picture".into()));
            }
            match (self.library.avcodec_receive_frame)(self.context, frame.frame) {
                AGAIN => Ok(Taken::Nothing),
                END => Ok(Taken::End),
                code if code < 0 => Ok(Taken::Nothing),
                _ if frame.is(self.shape) => Ok(Taken::Picture(frame)),
                _ => Err(Wrong::File("the video's pictures change their shape".into())),
            }
        }
    }

    /// Leaves out pictures that no other one needs.
    pub fn hurry(&mut self, hurry: bool) {
        // SAFETY: an open context. 8 is AVDISCARD_NONREF, 0 the default.
        unsafe { self.set(c"skip_frame", if hurry { 8 } else { 0 }) };
    }

    /// Forgets what it was given.
    pub fn flush(&mut self) {
        // SAFETY: an open context.
        unsafe { (self.library.avcodec_flush_buffers)(self.context) };
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: both are ours or nothing, and both functions take nothing.
        unsafe {
            (self.library.av_packet_free)(&mut self.packet);
            (self.library.avcodec_free_context)(&mut self.context);
        }
    }
}

pub struct Picture {
    library: &'static Library,
    frame: *mut Head,
}

// SAFETY: a frame is counted by FFmpeg, across threads.
unsafe impl Send for Picture {}

impl Picture {
    fn head(&self) -> &Head {
        // SAFETY: there is none without a frame.
        unsafe { &*self.frame }
    }

    fn is(&mut self, shape: Shape) -> bool {
        let head = self.head();
        let sizes = [(head.width, shape.width), (head.height, shape.height)];
        sizes.iter().all(|(own, told)| i64::from(*own) == i64::from(*told))
            && PLANES.contains(&head.format)
            && head.data[..3].iter().all(|plane| !plane.is_null())
            && head.stride[0] >= head.width
            && head.stride[1..3].iter().all(|stride| *stride >= head.width / 2)
    }

    pub fn at(&self) -> i64 {
        self.head().pts
    }

    /// As the graphics card takes it: the light, and the two colours in turns.
    pub fn write(&self, [light, colors]: &mut [Vec<u8>; 2]) {
        let head = self.head();
        let (width, height) = (head.width as usize, head.height as usize);
        let row = |plane: usize, row: usize, length: usize| {
            // SAFETY: `is` has looked at the sizes; the planes have as many rows.
            unsafe { std::slice::from_raw_parts(head.data[plane].add(row * head.stride[plane] as usize), length) }
        };
        light.clear();
        for y in 0..height {
            light.extend_from_slice(row(0, y, width));
        }
        colors.resize(width * (height / 2), 0);
        for (y, line) in colors.chunks_exact_mut(width).enumerate() {
            let (blue, red) = (row(1, y, width / 2), row(2, y, width / 2));
            for ((to, blue), red) in line.as_chunks_mut::<2>().0.iter_mut().zip(blue).zip(red) {
                *to = [*blue, *red];
            }
        }
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: ours, or nothing.
        unsafe { (self.library.av_frame_free)(&mut self.frame) };
    }
}
