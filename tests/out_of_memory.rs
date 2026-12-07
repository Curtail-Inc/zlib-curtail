//! Out of memory gives zlib's error codes, never an abort.
//!
//! This binary's global allocator refuses the N-th allocation, for N = 0, 1, 2, … until a run makes
//! no N-th allocation. The functions that allocate through it (compress, uncompress and the gz
//! functions; the stream functions use the caller's `zalloc` or `malloc`) must then return what
//! zlib 1.3.1 returns when its `malloc` fails: `Z_MEM_ERROR`, -1 or 0 with `gzerror` "out of memory",
//! or NULL from `gzopen`. Which allocation fails is not compared with zlib: when and how often the
//! library allocates is not part of the interface. An abort ends the binary, which fails the test.

use core::ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use z as _;

const Z_OK: c_int = 0;
const Z_MEM_ERROR: c_int = -4;

unsafe extern "C" {
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: c_int,
    ) -> c_int;
    fn uncompress(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
    ) -> c_int;
    fn compressBound(source_len: c_ulong) -> c_ulong;
    fn gzopen(path: *const c_char, mode: *const c_char) -> *mut c_void;
    fn gzdopen(fd: c_int, mode: *const c_char) -> *mut c_void;
    fn gzwrite(file: *mut c_void, buf: *const c_void, len: c_uint) -> c_int;
    fn gzread(file: *mut c_void, buf: *mut c_void, len: c_uint) -> c_int;
    fn gzclose(file: *mut c_void) -> c_int;
    fn gzerror(file: *mut c_void, errnum: *mut c_int) -> *const c_char;
}

/// The global allocator, refusing allocation number `FAIL_AT` (counted from 0) while armed.
struct Failing;

static ARMED: AtomicBool = AtomicBool::new(false);
static COUNT: AtomicUsize = AtomicUsize::new(0);
static FAIL_AT: AtomicUsize = AtomicUsize::new(0);
static FAILED: AtomicBool = AtomicBool::new(false);

// SAFETY: every block comes from System and goes back to it; a refusal is a null pointer, which
// GlobalAlloc allows.
unsafe impl GlobalAlloc for Failing {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ARMED.load(Ordering::SeqCst)
            && COUNT.fetch_add(1, Ordering::SeqCst) == FAIL_AT.load(Ordering::SeqCst)
        {
            FAILED.store(true, Ordering::SeqCst);
            return core::ptr::null_mut();
        }
        // SAFETY: as GlobalAlloc::alloc's contract, passed on.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from System.alloc with `layout`.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Failing = Failing;

/// Run `f` with allocation `n` refused, for n = 0, 1, … until a run refuses none; `f` gets n and
/// checks its own results (with the allocator disarmed again).
fn sweep(name: &str, mut f: impl FnMut(usize, &mut dyn FnMut(bool))) {
    let mut n = 0;
    loop {
        FAILED.store(false, Ordering::SeqCst);
        let mut arm = |on: bool| {
            if on {
                COUNT.store(0, Ordering::SeqCst);
                FAIL_AT.store(n, Ordering::SeqCst);
            }
            ARMED.store(on, Ordering::SeqCst);
        };
        f(n, &mut arm);
        ARMED.store(false, Ordering::SeqCst);
        if !FAILED.load(Ordering::SeqCst) {
            println!("{name}: {n} allocations, each refused in turn");
            return;
        }
        n += 1;
    }
}

fn data() -> Vec<u8> {
    let words: [&[u8]; 6] = [
        b"deflate ",
        b"inflate ",
        b"window ",
        b"huffman ",
        b"zlib ",
        b"stream ",
    ];
    let mut x: u32 = 1;
    let mut v = Vec::with_capacity(100_000);
    while v.len() < 100_000 {
        x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
        v.extend_from_slice(words[(x >> 24) as usize % 6]);
    }
    v.truncate(100_000);
    v
}

/// gzerror's code and text.
fn gz_error(file: *mut c_void) -> (c_int, String) {
    let mut err = 0;
    // SAFETY: an open gzFile; the text is valid until the next call on it.
    let text = unsafe { CStr::from_ptr(gzerror(file, &mut err)) };
    (err, text.to_string_lossy().into_owned())
}

fn main() {
    let src = data();
    let bound = unsafe { compressBound(src.len() as c_ulong) } as usize;
    let mut zipped = vec![0u8; bound];
    let mut zn = bound as c_ulong;
    // SAFETY: buffers of the sizes given.
    assert_eq!(
        unsafe {
            compress2(
                zipped.as_mut_ptr(),
                &mut zn,
                src.as_ptr(),
                src.len() as c_ulong,
                6,
            )
        },
        Z_OK
    );
    zipped.truncate(zn as usize);

    sweep("compress2", |n, arm| {
        let mut out = vec![0u8; bound];
        let mut len = bound as c_ulong;
        arm(true);
        // SAFETY: buffers of the sizes given.
        let r = unsafe {
            compress2(
                out.as_mut_ptr(),
                &mut len,
                src.as_ptr(),
                src.len() as c_ulong,
                6,
            )
        };
        arm(false);
        match r {
            Z_OK => assert_eq!(
                &out[..len as usize],
                &zipped[..],
                "compress2, allocation {n} refused"
            ),
            Z_MEM_ERROR => {}
            r => panic!("compress2, allocation {n} refused: {r}"),
        }
    });

    for room in [src.len(), 10] {
        sweep(&format!("uncompress into {room} bytes"), |n, arm| {
            let mut out = vec![0u8; room];
            let mut len = room as c_ulong;
            arm(true);
            // SAFETY: buffers of the sizes given.
            let r = unsafe {
                uncompress(
                    out.as_mut_ptr(),
                    &mut len,
                    zipped.as_ptr(),
                    zipped.len() as c_ulong,
                )
            };
            arm(false);
            match r {
                Z_OK => assert_eq!(
                    &out[..len as usize],
                    &src[..],
                    "uncompress, allocation {n} refused"
                ),
                // -5: the 10-byte destination is too small, as without a refusal.
                Z_MEM_ERROR | -5 => {}
                r => panic!("uncompress, allocation {n} refused: {r}"),
            }
        });
    }

    let dir = std::env::temp_dir().join(format!("zlib-curtail-oom-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.gz");
    let cpath = std::ffi::CString::new(path.to_str().unwrap()).unwrap();

    for by_fd in [false, true] {
        sweep(
            if by_fd {
                "gzdopen, gzwrite, gzclose"
            } else {
                "gzopen, gzwrite, gzclose"
            },
            |n, arm| {
                let _ = std::fs::remove_file(&path);
                let fd = if by_fd {
                    let f = std::fs::File::create(&path).unwrap();
                    std::os::fd::IntoRawFd::into_raw_fd(f)
                } else {
                    -1
                };
                arm(true);
                // SAFETY: NUL-terminated strings; a descriptor this test owns.
                let file = unsafe {
                    if by_fd {
                        gzdopen(fd, c"wb".as_ptr())
                    } else {
                        gzopen(cpath.as_ptr(), c"wb".as_ptr())
                    }
                };
                if file.is_null() {
                    arm(false);
                    // zlib allocates before it opens: a refused gzopen leaves no file behind.
                    assert!(
                        by_fd || !path.exists(),
                        "gzopen, allocation {n} refused: NULL, but the file was created"
                    );
                    if by_fd {
                        // SAFETY: gzdopen failed, so the descriptor is still ours.
                        unsafe { libc::close(fd) };
                    }
                    return;
                }
                // SAFETY: an open gzFile and a buffer of the length given.
                let w = unsafe { gzwrite(file, src.as_ptr().cast(), src.len() as c_uint) };
                arm(false);
                let (err, text) = gz_error(file);
                arm(true);
                // SAFETY: an open gzFile, closed once.
                let c = unsafe { gzclose(file) };
                arm(false);
                if w == 0 {
                    assert_eq!(
                        (err, text.as_str()),
                        (Z_MEM_ERROR, "out of memory"),
                        "gzwrite, allocation {n} refused"
                    );
                } else {
                    assert_eq!(w as usize, src.len(), "gzwrite, allocation {n} refused");
                }
                assert!(
                    c == Z_OK || c == Z_MEM_ERROR,
                    "gzclose, allocation {n} refused: {c}"
                );
                if w != 0 && c == Z_OK {
                    let back = read_gz(&cpath);
                    assert_eq!(
                        back, src,
                        "gzwrite, allocation {n} refused: the file doesn't read back"
                    );
                }
            },
        );
    }

    // A write that fails (a read-only descriptor), so the error message and the copy of the unwritten
    // input are allocated too: each refusal is out of memory, as zlib reports when its malloc for the
    // message fails; otherwise the write's own error.
    // Transparent, and level 0 (output larger than the buffer), so the write happens within gzwrite.
    std::fs::write(&path, b"").unwrap();
    for mode in [c"wT", c"wb0"] {
        sweep(
            &format!("gzdopen {mode:?} on a read-only descriptor, gzwrite failing, gzclose"),
            |n, arm| {
                let fd = std::os::fd::IntoRawFd::into_raw_fd(std::fs::File::open(&path).unwrap());
                arm(true);
                // SAFETY: a NUL-terminated string; a descriptor this test owns.
                let file = unsafe { gzdopen(fd, mode.as_ptr()) };
                if file.is_null() {
                    arm(false);
                    // SAFETY: gzdopen failed, so the descriptor is still ours.
                    unsafe { libc::close(fd) };
                    return;
                }
                // SAFETY: an open gzFile and a buffer of the length given.
                let w = unsafe { gzwrite(file, src.as_ptr().cast(), src.len() as c_uint) };
                arm(false);
                let (err, text) = gz_error(file);
                arm(true);
                // SAFETY: an open gzFile, closed once.
                let c = unsafe { gzclose(file) };
                arm(false);
                assert_eq!(
                    w, 0,
                    "gzwrite to a read-only descriptor, allocation {n} refused"
                );
                match err {
                    Z_MEM_ERROR => assert_eq!(text, "out of memory", "allocation {n} refused"),
                    -1 => assert!(
                        text.starts_with("<fd:") && text.contains(": "),
                        "allocation {n} refused: {text}"
                    ),
                    e => panic!(
                        "gzwrite to a read-only descriptor, allocation {n} refused: {e} {text}"
                    ),
                }
                // Z_OK when the refusal left nothing to write (as zlib's gzclose_w).
                assert!(
                    [Z_OK, -1, Z_MEM_ERROR].contains(&c),
                    "gzclose, allocation {n} refused: {c}"
                );
            },
        );
    }

    // A file to read, written with no refusals.
    let _ = std::fs::remove_file(&path);
    // SAFETY: as above.
    unsafe {
        let f = gzopen(cpath.as_ptr(), c"wb".as_ptr());
        assert_eq!(
            gzwrite(f, src.as_ptr().cast(), src.len() as c_uint),
            src.len() as c_int
        );
        assert_eq!(gzclose(f), Z_OK);
    }
    sweep("gzopen, gzread, gzclose", |n, arm| {
        let mut out = vec![0u8; src.len() + 1];
        arm(true);
        // SAFETY: NUL-terminated strings.
        let file = unsafe { gzopen(cpath.as_ptr(), c"rb".as_ptr()) };
        if file.is_null() {
            arm(false);
            return;
        }
        // SAFETY: an open gzFile and a buffer of the length given.
        let r = unsafe { gzread(file, out.as_mut_ptr().cast(), out.len() as c_uint) };
        arm(false);
        let (err, text) = gz_error(file);
        // Data decoded before the error comes first (zlib 1.4); the error is reported by the next read.
        // SAFETY: as above.
        let again = unsafe { gzread(file, out[src.len()..].as_mut_ptr().cast(), 1) };
        // SAFETY: an open gzFile, closed once.
        unsafe { gzclose(file) };
        if r == -1 || (r as usize) < src.len() {
            assert_eq!(
                (err, text.as_str()),
                (Z_MEM_ERROR, "out of memory"),
                "gzread, allocation {n} refused"
            );
            assert_eq!(again, -1, "gzread, allocation {n} refused");
        }
        if r != -1 {
            assert_eq!(
                &out[..r as usize],
                &src[..r as usize],
                "gzread, allocation {n} refused"
            );
        }
    });

    std::fs::remove_dir_all(&dir).unwrap();
    println!("out_of_memory: ok");
}

fn read_gz(path: &CStr) -> Vec<u8> {
    let mut out = vec![0u8; 200_000];
    // SAFETY: NUL-terminated strings; an open gzFile and a buffer of the length given.
    unsafe {
        let f = gzopen(path.as_ptr(), c"rb".as_ptr());
        assert!(!f.is_null());
        let n = gzread(f, out.as_mut_ptr().cast(), out.len() as c_uint);
        assert!(n >= 0);
        gzclose(f);
        out.truncate(n as usize);
    }
    out
}
