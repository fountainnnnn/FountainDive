//! Objective-C ABI shared by the NSWorkspace query and HUD. Use each selector's
//! fixed signature. A variadic declaration passes the wrong registers on arm64.
use std::ffi::{CStr, c_char, c_void};

pub(crate) type Id = *mut c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    pub(crate) fn sel_registerName(name: *const c_char) -> Id;
    pub(crate) fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> Id;
    fn objc_autoreleasePoolPop(pool: Id);
}

macro_rules! msg {
    ($object:expr, $method:literal, $ret:ty $(, $t:ty => $v:expr)* $(,)?) => {{
        use $crate::desktop::macos::objc::{Id, objc_msgSend, sel_registerName};
        let send: unsafe extern "C" fn(Id, Id, $($t),*) -> $ret = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        send($object, sel_registerName($method.as_ptr()), $($v),*)
    }};
}
pub(crate) use msg;

pub(crate) fn class(name: &CStr) -> Id {
    unsafe { objc_getClass(name.as_ptr()) }
}

pub(crate) struct Pool(Id);
impl Pool {
    pub(crate) fn new() -> Self {
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

// Objective-C BOOL is C bool on Apple Silicon and signed char on Intel Macs.
#[cfg(target_arch = "aarch64")]
pub(crate) type ObjcBool = bool;
#[cfg(target_arch = "aarch64")]
pub(crate) const YES: ObjcBool = true;
#[cfg(target_arch = "aarch64")]
pub(crate) const NO: ObjcBool = false;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) type ObjcBool = i8;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) const YES: ObjcBool = 1;
#[cfg(not(target_arch = "aarch64"))]
pub(crate) const NO: ObjcBool = 0;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    static NSDeviceRGBColorSpace: Id;
}

/// Autoreleased premultiplied RGBA representation for the main-thread image owner.
pub(crate) fn rgba_bitmap(width: u32, height: u32) -> Id {
    unsafe {
        let rep = msg!(class(c"NSBitmapImageRep"), c"alloc", Id);
        let rep = msg!(rep, c"initWithBitmapDataPlanes:pixelsWide:pixelsHigh:bitsPerSample:samplesPerPixel:hasAlpha:isPlanar:colorSpaceName:bytesPerRow:bitsPerPixel:", Id,
            *mut *mut u8 => std::ptr::null_mut(), isize => width as isize, isize => height as isize,
            isize => 8, isize => 4, ObjcBool => YES, ObjcBool => NO,
            Id => NSDeviceRGBColorSpace, isize => width as isize * 4, isize => 32);
        msg!(rep, c"autorelease", Id)
    }
}
