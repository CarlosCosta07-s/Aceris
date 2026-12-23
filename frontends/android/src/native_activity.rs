//! Android `NativeActivity` host over raw FFI (no NDK glue library, no crates).
//!
//! STATUS: written without an Android device or NDK at hand. It is type-checked
//! on Linux (`RUSTFLAGS="--cfg aceris_typecheck_native" cargo check`) and built
//! for `aarch64-linux-android` by the repository CI, but has never been run on a
//! device. Application logic (intro, library, gamepad overlay, touch) lives in
//! `app.rs` and is unit-tested on every platform.
//!
//! Threading follows `android_native_app_glue`: the activity callbacks run on
//! the UI thread and only record state under a mutex and wake the app thread's
//! `ALooper`; the app thread owns the emulator, the input queue attachment and
//! the window, and renders at ~60 Hz.

use crate::aaudio::AAudioOutput;
use crate::app::{App, Pointer, Screen};
use crate::performance::FramePerformanceMonitor;
use aceris_core::input_mapping::{GamepadAxisSettings, GamepadMapping, gamepad_model_uuid};
use aceris_graphics::{
    GraphicsBackend, GraphicsPresenter, PicaVertexComputeExecutor, PresentationOptions,
};
use raw_window_handle::{
    AndroidDisplayHandle, AndroidNdkWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[repr(C)]
pub struct NativeActivityCallbacks {
    on_start: Option<unsafe extern "C" fn(*mut NativeActivity)>,
    on_resume: Option<unsafe extern "C" fn(*mut NativeActivity)>,
    on_save_instance_state:
        Option<unsafe extern "C" fn(*mut NativeActivity, *mut usize) -> *mut c_void>,
    on_pause: Option<unsafe extern "C" fn(*mut NativeActivity)>,
    on_stop: Option<unsafe extern "C" fn(*mut NativeActivity)>,
    on_destroy: Option<unsafe extern "C" fn(*mut NativeActivity)>,
    on_window_focus_changed: Option<unsafe extern "C" fn(*mut NativeActivity, c_int)>,
    on_native_window_created: Option<unsafe extern "C" fn(*mut NativeActivity, *mut c_void)>,
    on_native_window_resized: Option<unsafe extern "C" fn(*mut NativeActivity, *mut c_void)>,
    on_native_window_redraw_needed: Option<unsafe extern "C" fn(*mut NativeActivity, *mut c_void)>,
    on_native_window_destroyed: Option<unsafe extern "C" fn(*mut NativeActivity, *mut c_void)>,
    on_input_queue_created: Option<unsafe extern "C" fn(*mut NativeActivity, *mut c_void)>,
    on_input_queue_destroyed: Option<unsafe extern "C" fn(*mut NativeActivity, *mut c_void)>,
    on_content_rect_changed: Option<unsafe extern "C" fn(*mut NativeActivity, *const c_void)>,
    on_configuration_changed: Option<unsafe extern "C" fn(*mut NativeActivity)>,
    on_low_memory: Option<unsafe extern "C" fn(*mut NativeActivity)>,
}

#[repr(C)]
pub struct NativeActivity {
    callbacks: *mut NativeActivityCallbacks,
    vm: *mut c_void,
    env: *mut c_void,
    clazz: *mut c_void,
    internal_data_path: *const c_char,
    external_data_path: *const c_char,
    sdk_version: i32,
    instance: *mut c_void,
    asset_manager: *mut c_void,
    obb_path: *const c_char,
}

#[repr(C)]
struct NativeWindowBuffer {
    width: i32,
    height: i32,
    stride: i32,
    format: i32,
    bits: *mut c_void,
    reserved: [u32; 6],
}

#[cfg_attr(target_os = "android", link(name = "android"))]
unsafe extern "C" {
    fn ANativeWindow_getWidth(window: *mut c_void) -> i32;
    fn ANativeWindow_getHeight(window: *mut c_void) -> i32;
    fn ANativeWindow_setBuffersGeometry(
        window: *mut c_void,
        width: i32,
        height: i32,
        format: i32,
    ) -> i32;
    fn ANativeWindow_lock(
        window: *mut c_void,
        out_buffer: *mut NativeWindowBuffer,
        in_out_dirty_bounds: *mut c_void,
    ) -> i32;
    fn ANativeWindow_unlockAndPost(window: *mut c_void) -> i32;
    fn ANativeWindow_acquire(window: *mut c_void);
    fn ANativeWindow_release(window: *mut c_void);

    fn ALooper_prepare(options: c_int) -> *mut c_void;
    fn ALooper_pollOnce(
        timeout_millis: c_int,
        out_fd: *mut c_int,
        out_events: *mut c_int,
        out_data: *mut *mut c_void,
    ) -> c_int;
    fn ALooper_wake(looper: *mut c_void);

    fn AInputQueue_attachLooper(
        queue: *mut c_void,
        looper: *mut c_void,
        ident: c_int,
        callback: *const c_void,
        data: *mut c_void,
    );
    fn AInputQueue_detachLooper(queue: *mut c_void);
    fn AInputQueue_getEvent(queue: *mut c_void, out_event: *mut *mut c_void) -> i32;
    fn AInputQueue_preDispatchEvent(queue: *mut c_void, event: *mut c_void) -> i32;
    fn AInputQueue_finishEvent(queue: *mut c_void, event: *mut c_void, handled: c_int);

    fn AInputEvent_getType(event: *const c_void) -> i32;
    fn AInputEvent_getSource(event: *const c_void) -> i32;
    fn AInputEvent_getDeviceId(event: *const c_void) -> i32;
    fn AKeyEvent_getAction(event: *const c_void) -> i32;
    fn AKeyEvent_getKeyCode(event: *const c_void) -> i32;
    fn AKeyEvent_getMetaState(event: *const c_void) -> i32;
    fn AMotionEvent_getAction(event: *const c_void) -> i32;
    fn AMotionEvent_getPointerCount(event: *const c_void) -> usize;
    fn AMotionEvent_getPointerId(event: *const c_void, index: usize) -> i32;
    fn AMotionEvent_getX(event: *const c_void, index: usize) -> f32;
    fn AMotionEvent_getY(event: *const c_void, index: usize) -> f32;
    fn AMotionEvent_getAxisValue(event: *const c_void, axis: i32, pointer_index: usize) -> f32;
}

#[cfg(target_os = "android")]
unsafe extern "C" {
    fn gettid() -> i32;
}

const WINDOW_FORMAT_RGBA_8888: i32 = 1;
const ALOOPER_PREPARE_ALLOW_NON_CALLBACKS: c_int = 1;
const LOOPER_ID_INPUT: c_int = 1;
const INPUT_EVENT_TYPE_KEY: i32 = 1;
const INPUT_EVENT_TYPE_MOTION: i32 = 2;
const KEY_ACTION_DOWN: i32 = 0;
const KEY_ACTION_UP: i32 = 1;
const META_SHIFT_ON: i32 = 0x01;
const META_CAPS_LOCK_ON: i32 = 0x0010_0000;
const MOTION_ACTION_MASK: i32 = 0xFF;
const MOTION_ACTION_POINTER_INDEX_MASK: i32 = 0xFF00;
const MOTION_ACTION_POINTER_INDEX_SHIFT: i32 = 8;
const MOTION_ACTION_UP: i32 = 1;
const MOTION_ACTION_MOVE: i32 = 2;
const MOTION_ACTION_CANCEL: i32 = 3;
const MOTION_ACTION_POINTER_UP: i32 = 6;
const MOTION_ACTION_HOVER_MOVE: i32 = 7;
const MOTION_ACTION_SCROLL: i32 = 8;
const MOTION_ACTION_HOVER_ENTER: i32 = 9;
const MOTION_ACTION_HOVER_EXIT: i32 = 10;
const INPUT_SOURCE_CLASS_MASK: u32 = 0x0000_00FF;
const INPUT_SOURCE_CLASS_JOYSTICK: u32 = 0x0000_0010;
const INPUT_SOURCE_GAMEPAD: u32 = 0x0000_0401;
const INPUT_SOURCE_DPAD: u32 = 0x0000_0201;
const MOTION_AXIS_X: i32 = 0;
const MOTION_AXIS_Y: i32 = 1;
const MOTION_AXIS_Z: i32 = 11;
const MOTION_AXIS_RZ: i32 = 14;
const MOTION_AXIS_LTRIGGER: i32 = 17;
const MOTION_AXIS_RTRIGGER: i32 = 18;
const FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
const ANDROID_LOG_INFO: i32 = 4;
const ANDROID_LOG_ERROR: i32 = 6;

#[cfg(target_os = "android")]
#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(priority: i32, tag: *const c_char, text: *const c_char) -> i32;
}

/// Writes startup diagnostics to Android's native log, which remains available
/// even when the app thread exits before the first frame.
pub(crate) fn android_log_info(message: &str) {
    android_log(ANDROID_LOG_INFO, message);
}

fn android_log(priority: i32, message: &str) {
    #[cfg(target_os = "android")]
    {
        let tag = c"Aceris";
        let sanitized = message.replace('\0', " ");
        if let Ok(text) = std::ffi::CString::new(sanitized) {
            // SAFETY: both C strings remain alive for the duration of the call.
            unsafe { __android_log_write(priority, tag.as_ptr(), text.as_ptr()) };
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = priority;
        eprintln!("[Aceris] {message}");
    }
}

/// A raw pointer owned by the Android framework, stored as an address so it
/// can live in the shared state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Raw(usize);

impl Raw {
    fn new(pointer: *mut c_void) -> Self {
        Self(pointer as usize)
    }

    fn get(self) -> *mut c_void {
        self.0 as *mut c_void
    }

    fn is_null(self) -> bool {
        self.0 == 0
    }
}

/// State written by the UI-thread callbacks and consumed by the app thread.
#[derive(Debug, Default)]
struct Shared {
    window: Raw,
    window_generation: u64,
    queue: Raw,
    queue_generation: u64,
    resumed: bool,
    pause_generation: u64,
    focus_loss_generation: u64,
    destroyed: bool,
    looper: Raw,
}

type JniEnv = *mut c_void;
type JniObject = *mut c_void;
type JniMethod = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
union JniValue {
    int_value: i32,
    long_value: i64,
    object_value: JniObject,
}

fn jni_function<F: Copy>(handle: *mut c_void, index: usize) -> Option<F> {
    if handle.is_null() {
        return None;
    }
    // JNIEnv and JavaVM are pointers to pointers to their respective function tables.
    let table = unsafe { *(handle as *const *const *const c_void) };
    if table.is_null() {
        return None;
    }
    let address = unsafe { *table.add(index) };
    if address.is_null() {
        return None;
    }
    assert_eq!(size_of::<F>(), size_of::<*const c_void>());
    Some(unsafe { std::mem::transmute_copy::<*const c_void, F>(&address) })
}

type NewGlobalRefFn = unsafe extern "system" fn(JniEnv, JniObject) -> JniObject;
type DeleteGlobalRefFn = unsafe extern "system" fn(JniEnv, JniObject);
type AttachCurrentThreadFn =
    unsafe extern "system" fn(*mut c_void, *mut JniEnv, *mut c_void) -> i32;
type DetachCurrentThreadFn = unsafe extern "system" fn(*mut c_void) -> i32;

#[repr(C)]
struct JavaVmAttachArgs {
    version: c_int,
    name: *const c_char,
    group: JniObject,
}
type GetObjectClassFn = unsafe extern "system" fn(JniEnv, JniObject) -> JniObject;
type GetMethodIdFn =
    unsafe extern "system" fn(JniEnv, JniObject, *const c_char, *const c_char) -> JniMethod;
type NewStringUtfFn = unsafe extern "system" fn(JniEnv, *const c_char) -> JniObject;
type CallObjectMethodAFn =
    unsafe extern "system" fn(JniEnv, JniObject, JniMethod, *const JniValue) -> JniObject;
type CallIntMethodAFn =
    unsafe extern "system" fn(JniEnv, JniObject, JniMethod, *const JniValue) -> i32;
type CallVoidMethodAFn = unsafe extern "system" fn(JniEnv, JniObject, JniMethod, *const JniValue);
type DeleteLocalRefFn = unsafe extern "system" fn(JniEnv, JniObject);
type ExceptionCheckFn = unsafe extern "system" fn(JniEnv) -> u8;
type FindClassFn = unsafe extern "system" fn(JniEnv, *const c_char) -> JniObject;
type GetStaticMethodIdFn = GetMethodIdFn;
type CallStaticBooleanMethodAFn =
    unsafe extern "system" fn(JniEnv, JniObject, JniMethod, *const JniValue) -> u8;
type CallStaticObjectMethodAFn = CallObjectMethodAFn;
type NewObjectAFn = CallObjectMethodAFn;
type NewObjectArrayFn = unsafe extern "system" fn(JniEnv, i32, JniObject, JniObject) -> JniObject;
type SetObjectArrayElementFn = unsafe extern "system" fn(JniEnv, JniObject, i32, JniObject);
type GetStringUtfCharsFn = unsafe extern "system" fn(JniEnv, JniObject, *mut u8) -> *const c_char;
type ReleaseStringUtfCharsFn = unsafe extern "system" fn(JniEnv, JniObject, *const c_char);
type ExceptionClearFn = unsafe extern "system" fn(JniEnv);
type GetArrayLengthFn = unsafe extern "system" fn(JniEnv, JniObject) -> i32;
type GetIntArrayRegionFn = unsafe extern "system" fn(JniEnv, JniObject, i32, i32, *mut i32);
type NewIntArrayFn = unsafe extern "system" fn(JniEnv, i32) -> JniObject;
type SetIntArrayRegionFn = unsafe extern "system" fn(JniEnv, JniObject, i32, i32, *const i32);
type PushLocalFrameFn = unsafe extern "system" fn(JniEnv, i32) -> i32;
type PopLocalFrameFn = unsafe extern "system" fn(JniEnv, JniObject) -> JniObject;

/// Owns a JavaVM attachment on the app thread and polls anonymous playback
/// attributes. No notification-listener permission or track metadata is read.
struct AttachedMediaMonitor {
    java_vm: *mut c_void,
    env: JniEnv,
    activity: JniObject,
    detach_current_thread: DetachCurrentThreadFn,
    performance_hint_session: Option<JniObject>,
    performance_hint_report_method: Option<JniMethod>,
    performance_hint_close_method: Option<JniMethod>,
}

impl AttachedMediaMonitor {
    fn attach(java_vm: Raw, activity: Raw, sdk_version: i32) -> Option<Self> {
        // Keep JNI attachment available on the app thread for volume routing.
        // External-media queries are only made when AAudio exposes USAGE_GAME
        // (API 28+), so older Android versions never call that newer API.
        if java_vm.is_null() || activity.is_null() {
            return None;
        }
        let vm = java_vm.get();
        let attach: AttachCurrentThreadFn = jni_function(vm, 4)?;
        let detach: DetachCurrentThreadFn = jni_function(vm, 5)?;
        let mut env: JniEnv = ptr::null_mut();
        let mut attach_args = JavaVmAttachArgs {
            version: 0x0001_0006,
            name: b"aceris-android-app\0".as_ptr().cast(),
            group: ptr::null_mut(),
        };
        // Match the named JavaVMAttachArgs pattern used by PPSSPP. This makes
        // the native worker's JNI lifetime explicit and identifiable in dumps.
        // SAFETY: this worker thread is not attached yet; the VM owns the returned JNIEnv.
        if unsafe {
            attach(
                vm,
                &mut env,
                (&mut attach_args as *mut JavaVmAttachArgs).cast(),
            )
        } != 0
            || env.is_null()
        {
            return None;
        }
        let mut monitor = Self {
            java_vm: vm,
            env,
            activity: activity.get(),
            detach_current_thread: detach,
            performance_hint_session: None,
            performance_hint_report_method: None,
            performance_hint_close_method: None,
        };
        if sdk_version >= 31 {
            if let Some((session, report_method, close_method)) =
                monitor.create_performance_hint_session()
            {
                monitor.performance_hint_session = Some(session);
                monitor.performance_hint_report_method = Some(report_method);
                monitor.performance_hint_close_method = Some(close_method);
                android_log_info("Android PerformanceHintManager session enabled");
            }
        }
        Some(monitor)
    }

    /// Creates an optional API-31+ frame-work hint session for this long-lived
    /// render/emulation thread. Failure leaves normal emulation unchanged.
    fn create_performance_hint_session(
        &self,
    ) -> Option<(JniObject, JniMethod, JniMethod)> {
        let push: PushLocalFrameFn = jni_function(self.env, 19)?;
        let pop: PopLocalFrameFn = jni_function(self.env, 20)?;
        // SAFETY: this thread is attached to the VM and the local frame bounds
        // all temporary references created below.
        // SAFETY: this worker thread is attached to the VM.
        let pushed = unsafe { push(self.env, 16) };
        if pushed < 0 {
            self.take_exception();
            return None;
        }
        if self.take_exception() {
            return None;
        }

        let result = (|| {
            let activity_class = self.class_of(self.activity)?;
            let get_service = self.method(
                activity_class,
                b"getSystemService\\0",
                b"(Ljava/lang/String;)Ljava/lang/Object;\\0",
            )?;
            let service_name = self.new_string(b"performance_hint\\0")?;
            let call_object: CallObjectMethodAFn = jni_function(self.env, 36)?;
            let service_args = [JniValue {
                object_value: service_name,
            }];
            // SAFETY: activity is a live global reference; args match the JNI
            // descriptor of Context.getSystemService(String).
            let manager = unsafe {
                call_object(self.env, self.activity, get_service, service_args.as_ptr())
            };
            if manager.is_null() || self.take_exception() {
                return None;
            }

            let manager_class = self.class_of(manager)?;
            let create_session = self.method(
                manager_class,
                b"createHintSession\\0",
                b"([IJ)Landroid/os/PerformanceHintManager$Session;\\0",
            )?;
            let new_array: NewIntArrayFn = jni_function(self.env, 179)?;
            let set_region: SetIntArrayRegionFn = jni_function(self.env, 211)?;
            // SAFETY: gettid returns this attached Android worker's Linux TID.
            let tid = unsafe { gettid() };
            if tid <= 0 {
                return None;
            }
            // SAFETY: allocate a one-element Java int[] for this thread ID.
            let tids = unsafe { new_array(self.env, 1) };
            if tids.is_null() || self.take_exception() {
                return None;
            }
            // SAFETY: tids has exactly one element and the source points to one i32.
            unsafe { set_region(self.env, tids, 0, 1, &tid) };
            if self.take_exception() {
                return None;
            }

            let target_duration = i64::try_from(FRAME_INTERVAL.as_nanos()).ok()?;
            let session_args = [
                JniValue {
                    object_value: tids,
                },
                JniValue {
                    long_value: target_duration,
                },
            ];
            // SAFETY: the argument array matches createHintSession(int[], long).
            let session = unsafe {
                call_object(self.env, manager, create_session, session_args.as_ptr())
            };
            if session.is_null() || self.take_exception() {
                return None;
            }

            let session_class = self.class_of(session)?;
            let report_method = self.method(
                session_class,
                b"reportActualWorkDuration\\0",
                b"(J)V\\0",
            )?;
            let close_method = self.method(session_class, b"close\\0", b"()V\\0")?;
            let new_global: NewGlobalRefFn = jni_function(self.env, 21)?;
            // SAFETY: promote the session before the local frame is popped.
            let global_session = unsafe { new_global(self.env, session) };
            if global_session.is_null() || self.take_exception() {
                return None;
            }
            Some((global_session, report_method, close_method))
        })();

        // SAFETY: pops every temporary reference created in the local frame;
        // the returned session is a global reference and survives the pop.
        unsafe { pop(self.env, ptr::null_mut()) };
        self.take_exception();
        result
    }

    fn has_performance_hint(&self) -> bool {
        self.performance_hint_session.is_some()
            && self.performance_hint_report_method.is_some()
    }

    /// Reports the completed frame's host-side work duration to Android.
    /// This is a scheduling hint only; it never changes guest clocks or budgets.
    fn report_frame_work_duration(&self, duration: Duration) {
        let (Some(session), Some(method)) = (
            self.performance_hint_session,
            self.performance_hint_report_method,
        ) else {
            return;
        };
        let Ok(nanos) = i64::try_from(duration.as_nanos()) else {
            return;
        };
        if nanos <= 0 {
            return;
        }
        let Some(call): Option<CallVoidMethodAFn> = jni_function(self.env, 63) else {
            return;
        };
        let args = [JniValue { long_value: nanos }];
        // SAFETY: session is a live global ref and reportActualWorkDuration
        // takes one jlong argument.
        unsafe { call(self.env, session, method, args.as_ptr()) };
        self.take_exception();
    }

    fn exception_pending(&self) -> bool {
        let Some(check): Option<ExceptionCheckFn> = jni_function(self.env, 228) else {
            return false;
        };
        // SAFETY: self.env belongs to this attached thread.
        unsafe { check(self.env) != 0 }
    }

    fn clear_exception(&self) {
        let clear: Option<ExceptionClearFn> = jni_function(self.env, 17);
        if let Some(clear) = clear {
            // SAFETY: clearing a pending JNI exception on this attached thread.
            unsafe { clear(self.env) };
        }
    }

    fn delete_local(&self, object: JniObject) {
        if !object.is_null() {
            let delete: Option<DeleteLocalRefFn> = jni_function(self.env, 23);
            if let Some(delete) = delete {
                // SAFETY: object is a local reference created during this JNI call.
                unsafe { delete(self.env, object) };
            }
        }
    }

    fn method(
        &self,
        class: JniObject,
        name: &'static [u8],
        signature: &'static [u8],
    ) -> Option<JniMethod> {
        let get: GetMethodIdFn = jni_function(self.env, 33)?;
        // SAFETY: both static byte strings are NUL-terminated JNI method descriptors.
        let method = unsafe {
            get(
                self.env,
                class,
                name.as_ptr().cast(),
                signature.as_ptr().cast(),
            )
        };
        if method.is_null() || self.exception_pending() {
            self.clear_exception();
            None
        } else {
            Some(method)
        }
    }

    fn class_of(&self, object: JniObject) -> Option<JniObject> {
        let get: GetObjectClassFn = jni_function(self.env, 31)?;
        // SAFETY: object is a live local or global reference on this thread.
        let class = unsafe { get(self.env, object) };
        if class.is_null() || self.exception_pending() {
            self.clear_exception();
            None
        } else {
            Some(class)
        }
    }

    /// Returns the IDs of currently connected physical gamepads/joysticks.
    ///
    /// NativeActivity has no direct device hotplug callback, so query the
    /// framework inventory at a low frequency. JNI failures are not removals.
    fn connected_gamepad_ids(&self) -> Option<Vec<i32>> {
        let call_static: CallStaticObjectMethodAFn = jni_function(self.env, 116)?;
        let get_length: GetArrayLengthFn = jni_function(self.env, 171)?;
        let get_region: GetIntArrayRegionFn = jni_function(self.env, 203)?;
        let class = self.find_class(b"android/view/InputDevice\0")?;
        let Some(get_ids) = self.static_method(class, b"getDeviceIds\0", b"()[I\0") else {
            self.delete_local(class);
            return None;
        };
        // SAFETY: InputDevice.getDeviceIds() returns a fresh int[] local ref.
        let array = unsafe { call_static(self.env, class, get_ids, ptr::null()) };
        let array_failed = self.take_exception();
        if array.is_null() || array_failed {
            self.delete_local(class);
            return None;
        }
        // SAFETY: array is a live Java int[] local reference.
        let length = unsafe { get_length(self.env, array) };
        if length < 0 || self.take_exception() {
            self.delete_local(array);
            self.delete_local(class);
            return None;
        }
        let mut device_ids = vec![0; length as usize];
        if length > 0 {
            // SAFETY: the vector has exactly length writable i32 elements.
            unsafe { get_region(self.env, array, 0, length, device_ids.as_mut_ptr()) };
            if self.take_exception() {
                self.delete_local(array);
                self.delete_local(class);
                return None;
            }
        }
        self.delete_local(array);
        let Some(get_device) =
            self.static_method(class, b"getDevice\0", b"(I)Landroid/view/InputDevice;\0")
        else {
            self.delete_local(class);
            return None;
        };
        let Some(call_int): Option<CallIntMethodAFn> = jni_function(self.env, 51) else {
            self.delete_local(class);
            return None;
        };
        let mut gamepads = Vec::new();
        for id in device_ids {
            let args = [JniValue { int_value: id }];
            // SAFETY: InputDevice.getDevice(int) returns a local ref or null.
            let device = unsafe { call_static(self.env, class, get_device, args.as_ptr()) };
            let device_lookup_failed = self.take_exception();
            if device.is_null() || device_lookup_failed {
                continue;
            }
            let sources = self.class_of(device).and_then(|device_class| {
                let method = self.method(device_class, b"getSources\0", b"()I\0");
                self.delete_local(device_class);
                method.map(|method| {
                    // SAFETY: InputDevice.getSources() returns an int.
                    unsafe { call_int(self.env, device, method, ptr::null()) }
                })
            });
            self.delete_local(device);
            if self.take_exception() {
                continue;
            }
            if sources.is_some_and(is_gamepad_device_sources) {
                gamepads.push(id);
            }
        }
        self.delete_local(class);
        gamepads.sort_unstable();
        Some(gamepads)
    }

    /// Resolves a connected Android input device to the Aceris model-profile key.
    /// Missing or unsupported vendor/product IDs intentionally produce no model profile.
    fn gamepad_model_uuid(&self, device_id: i32) -> Option<[u8; 16]> {
        let call_static: CallStaticObjectMethodAFn = jni_function(self.env, 116)?;
        let call_int: CallIntMethodAFn = jni_function(self.env, 51)?;
        let class = self.find_class(b"android/view/InputDevice\0")?;
        let Some(get_device) =
            self.static_method(class, b"getDevice\0", b"(I)Landroid/view/InputDevice;\0")
        else {
            self.delete_local(class);
            return None;
        };
        let args = [JniValue {
            int_value: device_id,
        }];
        // SAFETY: getDevice(int) returns a local InputDevice reference or null.
        let device = unsafe { call_static(self.env, class, get_device, args.as_ptr()) };
        self.delete_local(class);
        if device.is_null() || self.take_exception() {
            return None;
        }
        let result = self.class_of(device).and_then(|device_class| {
            let vendor = self.method(device_class, b"getVendorId\0", b"()I\0");
            let product = self.method(device_class, b"getProductId\0", b"()I\0");
            let values = vendor.zip(product).map(|(vendor, product)| {
                // SAFETY: both InputDevice accessors return primitive int values.
                unsafe {
                    (
                        call_int(self.env, device, vendor, ptr::null()),
                        call_int(self.env, device, product, ptr::null()),
                    )
                }
            });
            self.delete_local(device_class);
            if self.take_exception() {
                None
            } else {
                values
                    .and_then(|(vendor, product)| gamepad_model_uuid(vendor as u32, product as u32))
            }
        });
        self.delete_local(device);
        result
    }

    /// Associates the physical volume rocker with game output after the first
    /// game frame, rather than calling into Java during Activity startup.
    fn set_volume_control_stream(&self) {
        const STREAM_MUSIC: i32 = 3;
        let Some(activity_class) = self.class_of(self.activity) else {
            return;
        };
        let Some(method) = self.method(activity_class, b"setVolumeControlStream\0", b"(I)V\0")
        else {
            self.delete_local(activity_class);
            return;
        };
        let call: Option<CallVoidMethodAFn> = jni_function(self.env, 63);
        if let Some(call) = call {
            let args = [JniValue {
                int_value: STREAM_MUSIC,
            }];
            // SAFETY: method and argument match Activity.setVolumeControlStream(int).
            unsafe { call(self.env, self.activity, method, args.as_ptr()) };
            if self.exception_pending() {
                self.clear_exception();
            }
        }
        self.delete_local(activity_class);
    }

    /// Clears a pending exception and reports whether there was one.
    fn take_exception(&self) -> bool {
        let pending = self.exception_pending();
        if pending {
            self.clear_exception();
        }
        pending
    }

    fn find_class(&self, name: &'static [u8]) -> Option<JniObject> {
        let find: FindClassFn = jni_function(self.env, 6)?;
        // SAFETY: `name` is a NUL-terminated JNI class name of a framework class,
        // visible to the system class loader used on natively attached threads.
        let class = unsafe { find(self.env, name.as_ptr().cast()) };
        if class.is_null() || self.take_exception() {
            None
        } else {
            Some(class)
        }
    }

    fn static_method(
        &self,
        class: JniObject,
        name: &'static [u8],
        signature: &'static [u8],
    ) -> Option<JniMethod> {
        let get: GetStaticMethodIdFn = jni_function(self.env, 113)?;
        // SAFETY: NUL-terminated JNI descriptors; `class` is a live reference.
        let method = unsafe {
            get(
                self.env,
                class,
                name.as_ptr().cast(),
                signature.as_ptr().cast(),
            )
        };
        if method.is_null() || self.take_exception() {
            None
        } else {
            Some(method)
        }
    }

    fn new_string(&self, text: &'static [u8]) -> Option<JniObject> {
        let new_string: NewStringUtfFn = jni_function(self.env, 167)?;
        // SAFETY: `text` is static NUL-terminated (modified) UTF-8.
        let string = unsafe { new_string(self.env, text.as_ptr().cast()) };
        if string.is_null() || self.take_exception() {
            None
        } else {
            Some(string)
        }
    }

    fn string_value(&self, string: JniObject) -> Option<String> {
        let get: GetStringUtfCharsFn = jni_function(self.env, 169)?;
        let release: ReleaseStringUtfCharsFn = jni_function(self.env, 170)?;
        // SAFETY: `string` is a java.lang.String reference; the chars are
        // released before returning.
        unsafe {
            let chars = get(self.env, string, ptr::null_mut());
            if chars.is_null() {
                self.take_exception();
                return None;
            }
            let text = CStr::from_ptr(chars).to_string_lossy().into_owned();
            release(self.env, string, chars);
            Some(text)
        }
    }

    /// Whether games in shared storage can be read: "All files access" on
    /// Android 11+, the runtime read permission on 6-10.
    fn storage_access_granted(&self, sdk_version: i32) -> Option<bool> {
        if sdk_version >= 30 {
            let class = self.find_class(b"android/os/Environment\0")?;
            let method = self.static_method(class, b"isExternalStorageManager\0", b"()Z\0");
            let call: Option<CallStaticBooleanMethodAFn> = jni_function(self.env, 119);
            let result = match (method, call) {
                // SAFETY: static boolean Environment.isExternalStorageManager().
                (Some(method), Some(call)) => {
                    let value = unsafe { call(self.env, class, method, ptr::null()) };
                    (!self.take_exception()).then_some(value != 0)
                }
                _ => None,
            };
            self.delete_local(class);
            return result;
        }
        if sdk_version >= 23 {
            let call_int: CallIntMethodAFn = jni_function(self.env, 51)?;
            let activity_class = self.class_of(self.activity)?;
            let method = self.method(
                activity_class,
                b"checkSelfPermission\0",
                b"(Ljava/lang/String;)I\0",
            );
            self.delete_local(activity_class);
            let method = method?;
            let permission = self.new_string(b"android.permission.READ_EXTERNAL_STORAGE\0")?;
            let args = [JniValue {
                object_value: permission,
            }];
            // SAFETY: Context.checkSelfPermission(String) on the live Activity.
            let status = unsafe { call_int(self.env, self.activity, method, args.as_ptr()) };
            self.delete_local(permission);
            if self.take_exception() {
                return None;
            }
            return Some(status == 0);
        }
        // Before Android 6 storage permissions are granted at install time.
        Some(true)
    }

    /// `Environment.getExternalStorageDirectory()` as a path.
    fn external_storage_root(&self) -> Option<PathBuf> {
        let call_static: CallStaticObjectMethodAFn = jni_function(self.env, 116)?;
        let call_object: CallObjectMethodAFn = jni_function(self.env, 36)?;
        let class = self.find_class(b"android/os/Environment\0")?;
        let method = self.static_method(
            class,
            b"getExternalStorageDirectory\0",
            b"()Ljava/io/File;\0",
        );
        // SAFETY: static Environment.getExternalStorageDirectory().
        let file = method
            .map(|method| unsafe { call_static(self.env, class, method, ptr::null()) })
            .filter(|file| !file.is_null() && !self.take_exception());
        self.delete_local(class);
        let file = file?;
        let path = self.class_of(file).and_then(|file_class| {
            let method = self.method(file_class, b"getAbsolutePath\0", b"()Ljava/lang/String;\0");
            self.delete_local(file_class);
            // SAFETY: File.getAbsolutePath() on a live File.
            let string = unsafe { call_object(self.env, file, method?, ptr::null()) };
            if string.is_null() || self.take_exception() {
                return None;
            }
            let text = self.string_value(string);
            self.delete_local(string);
            text
        });
        self.delete_local(file);
        path.filter(|text| !text.is_empty()).map(PathBuf::from)
    }

    /// Opens Android's permission UI for shared storage. The answer is read
    /// back with [`Self::storage_access_granted`] when the Activity resumes.
    fn request_storage_access(&self, sdk_version: i32) -> bool {
        if sdk_version >= 30 {
            return self.open_all_files_access_settings();
        }
        if sdk_version >= 23 {
            return self.request_legacy_storage_permissions();
        }
        false
    }

    fn open_all_files_access_settings(&self) -> bool {
        // Prefer the per-app page (`package:<id>`); some devices only ship the
        // generic list, so fall back to it.
        if self.start_settings_activity(
            b"android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION\0",
            true,
        ) {
            return true;
        }
        self.start_settings_activity(
            b"android.settings.MANAGE_ALL_FILES_ACCESS_PERMISSION\0",
            false,
        )
    }

    fn start_settings_activity(&self, action: &'static [u8], with_package: bool) -> bool {
        let (Some(new_object), Some(call_object), Some(call_static), Some(call_void)) = (
            jni_function::<NewObjectAFn>(self.env, 30),
            jni_function::<CallObjectMethodAFn>(self.env, 36),
            jni_function::<CallStaticObjectMethodAFn>(self.env, 116),
            jni_function::<CallVoidMethodAFn>(self.env, 63),
        ) else {
            return false;
        };
        let Some(intent_class) = self.find_class(b"android/content/Intent\0") else {
            return false;
        };
        let Some(action_string) = self.new_string(action) else {
            self.delete_local(intent_class);
            return false;
        };
        let mut locals = vec![intent_class, action_string];
        let intent = (|| {
            if !with_package {
                let constructor =
                    self.method(intent_class, b"<init>\0", b"(Ljava/lang/String;)V\0")?;
                let args = [JniValue {
                    object_value: action_string,
                }];
                // SAFETY: new Intent(String).
                let intent =
                    unsafe { new_object(self.env, intent_class, constructor, args.as_ptr()) };
                return (!intent.is_null() && !self.take_exception()).then_some(intent);
            }
            // "package:" + getPackageName()
            let activity_class = self.class_of(self.activity)?;
            locals.push(activity_class);
            let get_package = self.method(
                activity_class,
                b"getPackageName\0",
                b"()Ljava/lang/String;\0",
            )?;
            // SAFETY: Context.getPackageName().
            let package = unsafe { call_object(self.env, self.activity, get_package, ptr::null()) };
            if package.is_null() || self.take_exception() {
                return None;
            }
            locals.push(package);
            let package = self.string_value(package)?;
            let uri_text = CString::new(format!("package:{package}")).ok()?;
            let new_string: NewStringUtfFn = jni_function(self.env, 167)?;
            // SAFETY: NUL-terminated UTF-8 built above.
            let uri_string = unsafe { new_string(self.env, uri_text.as_ptr()) };
            if uri_string.is_null() || self.take_exception() {
                return None;
            }
            locals.push(uri_string);
            let uri_class = self.find_class(b"android/net/Uri\0")?;
            locals.push(uri_class);
            let parse = self.static_method(
                uri_class,
                b"parse\0",
                b"(Ljava/lang/String;)Landroid/net/Uri;\0",
            )?;
            let args = [JniValue {
                object_value: uri_string,
            }];
            // SAFETY: static Uri.parse(String).
            let uri = unsafe { call_static(self.env, uri_class, parse, args.as_ptr()) };
            if uri.is_null() || self.take_exception() {
                return None;
            }
            locals.push(uri);
            let constructor = self.method(
                intent_class,
                b"<init>\0",
                b"(Ljava/lang/String;Landroid/net/Uri;)V\0",
            )?;
            let args = [
                JniValue {
                    object_value: action_string,
                },
                JniValue { object_value: uri },
            ];
            // SAFETY: new Intent(String, Uri).
            let intent = unsafe { new_object(self.env, intent_class, constructor, args.as_ptr()) };
            (!intent.is_null() && !self.take_exception()).then_some(intent)
        })();
        let started = intent.is_some_and(|intent| {
            locals.push(intent);
            let Some(activity_class) = self.class_of(self.activity) else {
                return false;
            };
            locals.push(activity_class);
            let Some(start) = self.method(
                activity_class,
                b"startActivity\0",
                b"(Landroid/content/Intent;)V\0",
            ) else {
                return false;
            };
            let args = [JniValue {
                object_value: intent,
            }];
            // SAFETY: Activity.startActivity(Intent); a missing settings
            // screen throws ActivityNotFoundException, which is cleared here.
            unsafe { call_void(self.env, self.activity, start, args.as_ptr()) };
            !self.take_exception()
        });
        for local in locals {
            self.delete_local(local);
        }
        started
    }

    fn request_legacy_storage_permissions(&self) -> bool {
        let (Some(new_array), Some(set_element), Some(call_void)) = (
            jni_function::<NewObjectArrayFn>(self.env, 172),
            jni_function::<SetObjectArrayElementFn>(self.env, 174),
            jni_function::<CallVoidMethodAFn>(self.env, 63),
        ) else {
            return false;
        };
        let Some(string_class) = self.find_class(b"java/lang/String\0") else {
            return false;
        };
        // SAFETY: a two-element String[] filled below.
        let array = unsafe { new_array(self.env, 2, string_class, ptr::null_mut()) };
        self.delete_local(string_class);
        if array.is_null() || self.take_exception() {
            return false;
        }
        for (index, name) in [
            &b"android.permission.READ_EXTERNAL_STORAGE\0"[..],
            &b"android.permission.WRITE_EXTERNAL_STORAGE\0"[..],
        ]
        .into_iter()
        .enumerate()
        {
            let new_string: Option<NewStringUtfFn> = jni_function(self.env, 167);
            let Some(new_string) = new_string else {
                self.delete_local(array);
                return false;
            };
            // SAFETY: static NUL-terminated permission names.
            let value = unsafe { new_string(self.env, name.as_ptr().cast()) };
            if value.is_null() || self.take_exception() {
                self.delete_local(array);
                return false;
            }
            // SAFETY: index is within the array created above.
            unsafe { set_element(self.env, array, index as i32, value) };
            self.delete_local(value);
        }
        let requested = self.class_of(self.activity).is_some_and(|activity_class| {
            let method = self.method(
                activity_class,
                b"requestPermissions\0",
                b"([Ljava/lang/String;I)V\0",
            );
            self.delete_local(activity_class);
            let Some(method) = method else {
                return false;
            };
            let args = [
                JniValue {
                    object_value: array,
                },
                JniValue { int_value: 7 },
            ];
            // SAFETY: Activity.requestPermissions(String[], int).
            unsafe { call_void(self.env, self.activity, method, args.as_ptr()) };
            !self.take_exception()
        });
        self.delete_local(array);
        requested
    }

    /// Returns true when an active external playback session has USAGE_MEDIA.
    fn external_media_active(&self) -> Option<bool> {
        const AUDIO_USAGE_MEDIA: i32 = 1;
        let get_string: NewStringUtfFn = jni_function(self.env, 167)?;
        let call_object: CallObjectMethodAFn = jni_function(self.env, 36)?;
        let call_int: CallIntMethodAFn = jni_function(self.env, 51)?;

        let activity_class = self.class_of(self.activity)?;
        let get_system_service = self.method(
            activity_class,
            b"getSystemService\0",
            b"(Ljava/lang/String;)Ljava/lang/Object;\0",
        )?;
        // SAFETY: the service name is static NUL-terminated UTF-8.
        let service_name = unsafe { get_string(self.env, b"audio\0".as_ptr().cast()) };
        if service_name.is_null() {
            self.delete_local(activity_class);
            self.clear_exception();
            return None;
        }
        let service_args = [JniValue {
            object_value: service_name,
        }];
        // SAFETY: method ID and arguments match Context.getSystemService(String).
        let audio_manager = unsafe {
            call_object(
                self.env,
                self.activity,
                get_system_service,
                service_args.as_ptr(),
            )
        };
        self.delete_local(service_name);
        self.delete_local(activity_class);
        if audio_manager.is_null() || self.exception_pending() {
            self.clear_exception();
            return None;
        }

        let manager_class = self.class_of(audio_manager)?;
        let get_active = self.method(
            manager_class,
            b"getActivePlaybackConfigurations\0",
            b"()Ljava/util/List;\0",
        )?;
        // SAFETY: method ID is obtained from the AudioManager object's class.
        let configurations =
            unsafe { call_object(self.env, audio_manager, get_active, ptr::null()) };
        self.delete_local(manager_class);
        self.delete_local(audio_manager);
        if configurations.is_null() || self.exception_pending() {
            self.clear_exception();
            return None;
        }

        let list_class = self.class_of(configurations)?;
        let size_method = self.method(list_class, b"size\0", b"()I\0")?;
        let get_method = self.method(list_class, b"get\0", b"(I)Ljava/lang/Object;\0")?;
        // SAFETY: List.size() takes no arguments and returns an int.
        let size = unsafe { call_int(self.env, configurations, size_method, ptr::null()) };
        if self.exception_pending() {
            self.clear_exception();
            self.delete_local(list_class);
            self.delete_local(configurations);
            return None;
        }

        let mut found = false;
        for index in 0..size.clamp(0, 64) {
            let args = [JniValue { int_value: index }];
            // SAFETY: List.get(int) returns a local object reference for this index.
            let configuration =
                unsafe { call_object(self.env, configurations, get_method, args.as_ptr()) };
            if configuration.is_null() || self.exception_pending() {
                self.clear_exception();
                continue;
            }
            let Some(configuration_class) = self.class_of(configuration) else {
                self.delete_local(configuration);
                continue;
            };
            let Some(attributes_method) = self.method(
                configuration_class,
                b"getAudioAttributes\0",
                b"()Landroid/media/AudioAttributes;\0",
            ) else {
                self.delete_local(configuration_class);
                self.delete_local(configuration);
                continue;
            };
            // SAFETY: method ID matches AudioPlaybackConfiguration.getAudioAttributes().
            let attributes =
                unsafe { call_object(self.env, configuration, attributes_method, ptr::null()) };
            self.delete_local(configuration_class);
            self.delete_local(configuration);
            if attributes.is_null() || self.exception_pending() {
                self.clear_exception();
                continue;
            }

            let Some(attributes_class) = self.class_of(attributes) else {
                self.delete_local(attributes);
                continue;
            };
            let Some(usage_method) = self.method(attributes_class, b"getUsage\0", b"()I\0") else {
                self.delete_local(attributes_class);
                self.delete_local(attributes);
                continue;
            };
            // SAFETY: AudioAttributes.getUsage() returns an int.
            let usage = unsafe { call_int(self.env, attributes, usage_method, ptr::null()) };
            self.delete_local(attributes_class);
            self.delete_local(attributes);
            if self.exception_pending() {
                self.clear_exception();
                continue;
            }
            if usage == AUDIO_USAGE_MEDIA {
                found = true;
                break;
            }
        }
        self.delete_local(list_class);
        self.delete_local(configurations);
        Some(found)
    }
}

impl Drop for AttachedMediaMonitor {
    fn drop(&mut self) {
        if let Some(session) = self.performance_hint_session.take() {
            if let (Some(method), Some(call)) = (
                self.performance_hint_close_method.take(),
                jni_function::<CallVoidMethodAFn>(self.env, 63),
            ) {
                // SAFETY: this is the attached worker thread and the session is live.
                unsafe { call(self.env, session, method, ptr::null()) };
                self.take_exception();
            }
            if let Some(delete_global) = jni_function::<DeleteGlobalRefFn>(self.env, 22) {
                // SAFETY: balances the global ref created for the session.
                unsafe { delete_global(self.env, session) };
            }
        }
        // SAFETY: this is the same thread that was attached in attach().
        unsafe { (self.detach_current_thread)(self.java_vm) };
    }
}

struct Host {
    shared: Mutex<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    java_vm: Raw,
    activity_global: Raw,
    sdk_version: i32,
}

static HOST: Mutex<Option<std::sync::Arc<Host>>> = Mutex::new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn host() -> Option<std::sync::Arc<Host>> {
    lock(&HOST).clone()
}

fn update_shared(change: impl FnOnce(&mut Shared)) {
    if let Some(host) = host() {
        let looper = {
            let mut shared = lock(&host.shared);
            change(&mut shared);
            shared.looper
        };
        if !looper.is_null() {
            // SAFETY: the looper belongs to the live app thread; waking is thread-safe.
            unsafe { ALooper_wake(looper.get()) };
        }
    }
}

/// Entry point the Android runtime calls when the activity is created.
///
/// # Safety
/// Called by the framework with a valid `ANativeActivity` that outlives the
/// activity's callbacks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ANativeActivity_onCreate(
    activity: *mut NativeActivity,
    _saved_state: *mut c_void,
    _saved_state_size: usize,
) {
    // SAFETY: `activity` and its callback table are valid for the activity's lifetime.
    unsafe {
        std::panic::set_hook(Box::new(|panic| {
            android_log(ANDROID_LOG_ERROR, &format!("Rust panic: {panic}"));
        }));
        android_log(ANDROID_LOG_INFO, "ANativeActivity_onCreate entered");
        let callbacks = &mut *(*activity).callbacks;
        callbacks.on_resume = Some(on_resume);
        callbacks.on_pause = Some(on_pause);
        callbacks.on_window_focus_changed = Some(on_window_focus_changed);
        callbacks.on_destroy = Some(on_destroy);
        callbacks.on_native_window_created = Some(on_window_created);
        callbacks.on_native_window_destroyed = Some(on_window_destroyed);
        callbacks.on_input_queue_created = Some(on_queue_created);
        callbacks.on_input_queue_destroyed = Some(on_queue_destroyed);

        android_log(ANDROID_LOG_INFO, "NativeActivity callbacks registered");
        let games_dir = games_directory(&*activity);
        android_log(
            ANDROID_LOG_INFO,
            &format!("Games directory: {}", games_dir.display()),
        );
        let host = std::sync::Arc::new(Host {
            shared: Mutex::new(Shared::default()),
            thread: Mutex::new(None),
            java_vm: Raw::new((*activity).vm),
            // A global reference lets the app thread route the volume keys to
            // game audio later. Creating it is a single non-blocking JNI call;
            // a null result simply leaves those optional helpers disabled.
            activity_global: activity_global_reference(&*activity),
            sdk_version: (*activity).sdk_version,
        });
        *lock(&HOST) = Some(host.clone());
        let worker = host.clone();
        let handle = std::thread::Builder::new()
            .name("aceris-app".to_string())
            .spawn(move || {
                #[cfg(feature = "startup-probe-no-app")]
                run_startup_probe_thread(&worker, games_dir);

                #[cfg(feature = "startup-probe-app-frame")]
                run_startup_probe_thread(&worker, games_dir);

                #[cfg(not(any(
                    feature = "startup-probe-no-app",
                    feature = "startup-probe-app-frame"
                )))]
                run_app_thread(&worker, games_dir);
            });
        match handle {
            Ok(handle) => {
                android_log(ANDROID_LOG_INFO, "Application worker thread started");
                *lock(&host.thread) = Some(handle);
            }
            Err(error) => {
                android_log(
                    ANDROID_LOG_ERROR,
                    &format!("Could not start application worker thread: {error}"),
                );
            }
        }
    }
}

/// Creates a JNI global reference to the Java Activity on the UI thread.
fn activity_global_reference(activity: &NativeActivity) -> Raw {
    let env = activity.env;
    if env.is_null() || activity.clazz.is_null() {
        return Raw::default();
    }
    let Some(new_global): Option<NewGlobalRefFn> = jni_function(env, 21) else {
        return Raw::default();
    };
    // SAFETY: `env` belongs to this (UI) thread and `clazz` is the live Activity.
    Raw::new(unsafe { new_global(env, activity.clazz) })
}

/// `<external files>/games`, falling back to the internal data directory.
///
/// # Safety
/// The activity's path pointers must be null or valid C strings.
unsafe fn games_directory(activity: &NativeActivity) -> PathBuf {
    let from = |pointer: *const c_char| {
        if pointer.is_null() {
            return None;
        }
        // SAFETY: non-null pointers from the framework are NUL-terminated.
        let text = unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned();
        (!text.is_empty()).then(|| PathBuf::from(text))
    };
    let base = from(activity.external_data_path)
        .or_else(|| from(activity.internal_data_path))
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/aceris"));
    let games = base.join("games");
    match std::fs::create_dir_all(&games).and_then(|()| std::fs::metadata(&games)) {
        Ok(metadata) if metadata.is_dir() => android_log(
            ANDROID_LOG_INFO,
            &format!("Games directory ready: {}", games.display()),
        ),
        Ok(_) => android_log(
            ANDROID_LOG_ERROR,
            &format!("Games directory is not a directory: {}", games.display()),
        ),
        Err(error) => android_log(
            ANDROID_LOG_ERROR,
            &format!("Games directory unavailable: {} ({error})", games.display()),
        ),
    }
    games
}

fn log_storage_access(granted: bool) {
    android_log(
        ANDROID_LOG_INFO,
        if granted {
            "Shared storage access: granted"
        } else {
            "Shared storage access: missing"
        },
    );
}

/// Enables Android host timing logs when
/// `.aceris/android_performance_log_v1.txt` contains exactly `1`.
/// This is opt-in to avoid timing overhead in normal gameplay.
fn performance_logging_enabled(games_dir: &Path) -> bool {
    std::fs::read_to_string(
        games_dir
            .join(".aceris")
            .join("android_performance_log_v1.txt"),
    )
    .is_ok_and(|value| value.trim() == "1")
}

unsafe extern "C" fn on_resume(_activity: *mut NativeActivity) {
    update_shared(|shared| shared.resumed = true);
}

unsafe extern "C" fn on_pause(_activity: *mut NativeActivity) {
    update_shared(|shared| {
        shared.resumed = false;
        shared.pause_generation = shared.pause_generation.wrapping_add(1);
    });
}

unsafe extern "C" fn on_window_focus_changed(_activity: *mut NativeActivity, has_focus: c_int) {
    if has_focus == 0 {
        update_shared(|shared| {
            shared.focus_loss_generation = shared.focus_loss_generation.wrapping_add(1);
        });
    }
}

unsafe extern "C" fn on_destroy(activity: *mut NativeActivity) {
    update_shared(|shared| shared.destroyed = true);
    let host = lock(&HOST).take();
    if let Some(host) = host {
        let handle = lock(&host.thread).take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        // The Activity owns this global reference; release it on the callback
        // thread after the worker detached, even when the monitor was unavailable.
        if !host.activity_global.is_null() {
            let env = unsafe { (*activity).env };
            let delete_global: Option<DeleteGlobalRefFn> = jni_function(env, 22);
            if let Some(delete_global) = delete_global {
                // SAFETY: the app thread has joined, so no monitor call can use this reference.
                unsafe { delete_global(env, host.activity_global.get()) };
            }
        }
    }
}

unsafe extern "C" fn on_window_created(_activity: *mut NativeActivity, window: *mut c_void) {
    // SAFETY: the window is valid until `on_window_destroyed`; the extra
    // reference keeps it alive until the app thread has dropped it.
    unsafe { ANativeWindow_acquire(window) };
    update_shared(|shared| {
        let stale = std::mem::replace(&mut shared.window, Raw::new(window));
        shared.window_generation = shared.window_generation.wrapping_add(1);
        if !stale.is_null() {
            // SAFETY: balances the acquire taken for the replaced window.
            unsafe { ANativeWindow_release(stale.get()) };
        }
    });
}

unsafe extern "C" fn on_window_destroyed(_activity: *mut NativeActivity, window: *mut c_void) {
    update_shared(|shared| {
        if shared.window == Raw::new(window) {
            shared.window = Raw::default();
            shared.window_generation = shared.window_generation.wrapping_add(1);
        }
    });
    // SAFETY: balances the acquire in `on_window_created`. Rendering takes the
    // shared lock, so no draw is in flight once `update_shared` returned.
    unsafe { ANativeWindow_release(window) };
}

unsafe extern "C" fn on_queue_created(_activity: *mut NativeActivity, queue: *mut c_void) {
    update_shared(|shared| {
        shared.queue = Raw::new(queue);
        shared.queue_generation = shared.queue_generation.wrapping_add(1);
    });
}

unsafe extern "C" fn on_queue_destroyed(_activity: *mut NativeActivity, queue: *mut c_void) {
    update_shared(|shared| {
        if shared.queue == Raw::new(queue) {
            shared.queue = Raw::default();
            shared.queue_generation = shared.queue_generation.wrapping_add(1);
        }
    });
}

/// Owns the extra native-window reference required by the GPU surface.
struct AndroidGpuPresenter {
    presenter: Option<GraphicsPresenter>,
    window: NonNull<c_void>,
}

impl Drop for AndroidGpuPresenter {
    fn drop(&mut self) {
        // Destroy the WGPU surface before releasing the ANativeWindow reference.
        self.presenter.take();
        // SAFETY: create_android_gpu_presenter acquired this reference once.
        unsafe { ANativeWindow_release(self.window.as_ptr()) };
    }
}

/// Chooses an Android GPU backend with a persisted crash-recovery sequence.
///
/// PPSSPP selects a platform-appropriate backend and remembers backend startup
/// failures across process launches. Aceris uses an original Rust implementation
/// of the same recovery principle: Vulkan -> OpenGL ES -> software presentation.
fn android_backend_name(backend: GraphicsBackend) -> &'static str {
    match backend {
        GraphicsBackend::Auto => "auto",
        GraphicsBackend::OpenGl => "opengl",
        GraphicsBackend::Vulkan => "vulkan",
        GraphicsBackend::DirectX12 => "direct3d12",
        GraphicsBackend::Software => "software",
    }
}

fn fallback_android_backend_after_failure(failed: &str) -> GraphicsBackend {
    match failed.trim() {
        "vulkan" | "auto" => GraphicsBackend::OpenGl,
        "opengl" => GraphicsBackend::Software,
        _ => GraphicsBackend::Software,
    }
}

fn preferred_android_backend(sdk_version: i32) -> GraphicsBackend {
    // PPSSPP defaults to Vulkan on Android 8.1+ for 64-bit builds and uses
    // OpenGL on older/32-bit devices. Aceris APKs currently target ARM64.
    #[cfg(target_arch = "aarch64")]
    let vulkan_default = sdk_version >= 27;
    #[cfg(not(target_arch = "aarch64"))]
    let vulkan_default = sdk_version >= 30;
    if vulkan_default {
        GraphicsBackend::Vulkan
    } else {
        GraphicsBackend::OpenGl
    }
}

fn select_android_backend(sdk_version: i32, recovery_file: &Path) -> GraphicsBackend {
    if let Ok(failed) = std::fs::read_to_string(recovery_file) {
        match failed.trim() {
            "vulkan" => {
                let fallback = fallback_android_backend_after_failure("vulkan");
                let _ = std::fs::write(recovery_file, android_backend_name(fallback));
                eprintln!(
                    "Aceris Android startup: previous Vulkan initialization did not complete; retrying with OpenGL ES"
                );
                return fallback;
            }
            "opengl" => {
                let fallback = fallback_android_backend_after_failure("opengl");
                let _ = std::fs::write(recovery_file, android_backend_name(fallback));
                eprintln!(
                    "Aceris Android startup: previous OpenGL ES initialization did not complete; using software presentation"
                );
                return fallback;
            }
            "software" => return GraphicsBackend::Software,
            _ => {
                let _ = std::fs::remove_file(recovery_file);
            }
        }
    }

    match GraphicsBackend::from_env() {
        Ok(GraphicsBackend::Auto) => preferred_android_backend(sdk_version),
        Ok(backend) => backend,
        Err(error) => {
            eprintln!("GPU presentation configuration ignored: {error}");
            preferred_android_backend(sdk_version)
        }
    }
}

/// Attempts a native Vulkan or OpenGL ES presenter for the current ANativeWindow.
fn create_android_gpu_presenter(
    window: *mut c_void,
    width: u32,
    height: u32,
    sdk_version: i32,
    cache_directory: &Path,
    recovery_file: &Path,
) -> Option<AndroidGpuPresenter> {
    let backend = select_android_backend(sdk_version, recovery_file);
    if backend == GraphicsBackend::Software {
        return None;
    }
    let presentation_file = recovery_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("presentation.cfg");
    let presentation_options = match PresentationOptions::from_env_or_file(&presentation_file) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("Android presentation settings ignored; using safe defaults: {error}");
            PresentationOptions::default()
        }
    };
    if let Some(parent) = recovery_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Written before touching the driver. If the native driver terminates the
    // process during adapter/device/surface creation, the next launch chooses
    // the next backend instead of repeating the same crash indefinitely.
    if let Err(error) = std::fs::write(recovery_file, android_backend_name(backend)) {
        eprintln!("Could not persist Android GPU recovery state: {error}");
    }
    eprintln!(
        "Aceris Android startup: initializing {:?} presentation",
        backend
    );
    let window = NonNull::new(window)?;
    // SAFETY: this is called while the shared native-window lock is held.
    unsafe { ANativeWindow_acquire(window.as_ptr()) };

    let display = RawDisplayHandle::Android(AndroidDisplayHandle::new());
    let native_window = RawWindowHandle::AndroidNdk(AndroidNdkWindowHandle::new(window));
    // SAFETY: this object owns an extra ANativeWindow reference, released only
    // after its WGPU surface has been destroyed by Drop.
    match unsafe {
        GraphicsPresenter::new_with_cache_directory_and_options(
            Some(display),
            native_window,
            width,
            height,
            backend,
            Some(cache_directory),
            presentation_options,
        )
    } {
        Ok(presenter) => {
            let info = presenter.adapter_info();
            eprintln!(
                "Aceris Android GPU presentation: {} ({}, {})",
                info.name, info.backend, info.device_type
            );
            Some(AndroidGpuPresenter {
                presenter: Some(presenter),
                window,
            })
        }
        Err(error) => {
            eprintln!("Android GPU presentation unavailable; using CPU fallback: {error}");
            // SAFETY: balances the acquire above after surface creation failed.
            unsafe { ANativeWindow_release(window.as_ptr()) };
            None
        }
    }
}

#[cfg(all(feature = "startup-probe-no-app", feature = "startup-probe-app-frame"))]
compile_error!("select only one Android startup probe feature");

/// Diagnostic worker used by side-by-side APKs. The no-app variant verifies
/// thread/looper startup only; the app-frame variant additionally constructs
/// App and renders one CPU frame into memory without touching ANativeWindow.
#[cfg(any(feature = "startup-probe-no-app", feature = "startup-probe-app-frame"))]
fn run_startup_probe_thread(host: &Host, games_dir: PathBuf) {
    #[cfg(feature = "startup-probe-no-app")]
    let _ = &games_dir;

    android_log(ANDROID_LOG_INFO, "STARTUP_PROBE: worker thread entered");
    // SAFETY: this worker prepares and owns its Android looper.
    let looper = unsafe { ALooper_prepare(ALOOPER_PREPARE_ALLOW_NON_CALLBACKS) };
    if looper.is_null() {
        android_log(
            ANDROID_LOG_ERROR,
            "STARTUP_PROBE_FAIL: ALooper_prepare returned null",
        );
        return;
    }
    lock(&host.shared).looper = Raw::new(looper);
    android_log(ANDROID_LOG_INFO, "STARTUP_PROBE_OK: looper created");

    #[cfg(feature = "startup-probe-no-app")]
    android_log(
        ANDROID_LOG_INFO,
        "STARTUP_PROBE_OK: worker is idle without constructing App",
    );

    #[cfg(feature = "startup-probe-app-frame")]
    {
        android_log(ANDROID_LOG_INFO, "APP_FRAME_PROBE: calling App::new");
        let mut app = App::new(&games_dir);
        android_log(ANDROID_LOG_INFO, "APP_FRAME_PROBE_OK: App::new completed");
        app.resize(320, 480);
        let mut frame = Vec::new();
        app.step_into(&mut frame);
        if frame.len() == 320 * 480 * 4 {
            android_log(
                ANDROID_LOG_INFO,
                "APP_FRAME_PROBE_OK: first 320x480 CPU frame rendered",
            );
        } else {
            android_log(
                ANDROID_LOG_ERROR,
                &format!(
                    "APP_FRAME_PROBE_FAIL: unexpected frame size {} bytes",
                    frame.len()
                ),
            );
        }
    }

    loop {
        if lock(&host.shared).destroyed {
            break;
        }
        let mut fd = 0;
        let mut events = 0;
        let mut data = ptr::null_mut();
        // SAFETY: the looper is owned by this worker and all out-pointers are valid.
        unsafe {
            ALooper_pollOnce(250, &mut fd, &mut events, &mut data);
        }
    }

    lock(&host.shared).looper = Raw::default();
}

fn take_pause_generation_change(observed: &mut u64, current: u64) -> bool {
    if *observed == current {
        return false;
    }
    *observed = current;
    true
}

fn take_focus_loss_generation_change(observed: &mut u64, current: u64) -> bool {
    if *observed == current {
        return false;
    }
    *observed = current;
    true
}

fn take_window_generation_change(observed: &mut u64, current: u64) -> bool {
    if *observed == current {
        return false;
    }
    *observed = current;
    true
}

fn take_queue_generation_change(observed: &mut u64, current: u64) -> bool {
    if *observed == current {
        return false;
    }
    *observed = current;
    true
}

fn reset_after_input_queue_change(
    app: &mut App,
    pointer_scratch: &mut Vec<Pointer>,
    gamepads: &mut AndroidGamepadInputs,
) {
    android_log(
        ANDROID_LOG_INFO,
        "Android input queue changed; releasing transient host input",
    );
    pointer_scratch.clear();
    gamepads.clear();
    app.on_pause();
}

fn reset_after_window_focus_loss(
    app: &mut App,
    pointer_scratch: &mut Vec<Pointer>,
    gamepads: &mut AndroidGamepadInputs,
) {
    android_log(
        ANDROID_LOG_INFO,
        "Android window lost focus; releasing transient host input",
    );
    pointer_scratch.clear();
    gamepads.clear();
    app.on_pause();
}

fn native_window_identity_changed(
    previous_window: Raw,
    previous_generation: u64,
    current_window: Raw,
    current_generation: u64,
) -> bool {
    previous_window != current_window || previous_generation != current_generation
}

fn reset_after_native_window_change(
    gpu_presenter: &mut Option<AndroidGpuPresenter>,
    gpu_window: &mut Raw,
    gpu_window_generation: &mut u64,
    attempted_gpu_window: &mut Raw,
    size: &mut (u32, u32),
    cpu_geometry_size: &mut (u32, u32),
    next_frame: &mut Instant,
    current_generation: u64,
) {
    android_log(
        ANDROID_LOG_INFO,
        "Native window changed; releasing stale graphics surface",
    );
    gpu_presenter.take();
    *gpu_window = Raw::default();
    *gpu_window_generation = current_generation;
    *attempted_gpu_window = Raw::default();
    *size = (0, 0);
    *cpu_geometry_size = (0, 0);
    *next_frame = Instant::now() + FRAME_INTERVAL;
}

fn reset_after_activity_pause(
    app: &mut App,
    pointer_scratch: &mut Vec<Pointer>,
    gamepads: &mut AndroidGamepadInputs,
    gpu_presenter: &mut Option<AndroidGpuPresenter>,
    gpu_window: &mut Raw,
    attempted_gpu_window: &mut Raw,
    size: &mut (u32, u32),
    cpu_geometry_size: &mut (u32, u32),
    next_frame: &mut Instant,
) {
    android_log(
        ANDROID_LOG_INFO,
        "Activity paused; releasing graphics surface for safe resume",
    );
    gpu_presenter.take();
    *gpu_window = Raw::default();
    *attempted_gpu_window = Raw::default();
    *size = (0, 0);
    *cpu_geometry_size = (0, 0);
    pointer_scratch.clear();
    gamepads.clear();
    app.set_pica_vertex_compute_template(None);
    app.on_pause();
    *next_frame = Instant::now() + FRAME_INTERVAL;
}

/// The app thread: owns the emulator, input-queue attachment and rendering.
fn run_app_thread(host: &Host, games_dir: PathBuf) {
    android_log(ANDROID_LOG_INFO, "Application worker entered");
    // SAFETY: preparing a looper for this thread; it lives as long as the thread.
    let looper = unsafe { ALooper_prepare(ALOOPER_PREPARE_ALLOW_NON_CALLBACKS) };
    if looper.is_null() {
        android_log(ANDROID_LOG_ERROR, "ALooper_prepare returned null");
        return;
    }
    lock(&host.shared).looper = Raw::new(looper);
    android_log(ANDROID_LOG_INFO, "Android looper ready; constructing App");
    let mut app = App::new_background(&games_dir);
    android_log(
        ANDROID_LOG_INFO,
        "App::new_background completed; library scan is off the frame thread",
    );
    let settings_directory = games_dir.join(".aceris");
    let gpu_pipeline_cache_directory = settings_directory.join("gpu_pipeline_cache");
    let gpu_backend_recovery_file = settings_directory.join("android_gpu_backend_recovery_v1.txt");
    let mut frame = Vec::new();
    let mut performance_monitor =
        performance_logging_enabled(&games_dir).then(FramePerformanceMonitor::new);
    if performance_monitor.is_some() {
        eprintln!("Aceris Android performance logging enabled (5-second reports)");
    }
    // Audio is optional and is not needed by the launcher. Open it only after
    // a game has produced its first presented frame, like PPSSPP's post-graphics
    // initialization, so audio-device startup cannot block the Aceris interface.
    let mut audio: Option<AAudioOutput> = None;
    let mut audio_initialization_attempted = false;
    let mut media_monitor: Option<AttachedMediaMonitor> = None;
    app.set_external_media_detection_available(false);
    let mut external_media_playing = false;
    let mut last_media_poll = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut last_gamepad_poll = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut connected_gamepads: Option<Vec<i32>> = None;
    let mut gamepad_inputs = AndroidGamepadInputs::default();
    // Controller profiles include the active title identity; refresh them when
    // the user launches or closes a game while controllers remain connected.
    let mut loaded_gamepad_profile_identity = app.gamepad_profile_identity();
    let mut audio_pause_state = None;
    let mut last_audio_pause_error: Option<String> = None;
    let mut last_audio_diagnostic_update = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    let mut attached_queue = Raw::default();
    let mut attached_queue_generation = 0u64;
    // Reuse touch-event storage across motion callbacks instead of allocating
    // a new pointer Vec for every movement event.
    let mut pointer_scratch = Vec::with_capacity(10);
    let mut size = (0u32, 0u32);
    let mut gpu_presenter: Option<AndroidGpuPresenter> = None;
    let mut gpu_window = Raw::default();
    let mut gpu_window_generation = 0u64;
    let mut attempted_gpu_window = Raw::default();
    let mut cpu_geometry_size = (0u32, 0u32);
    let mut next_frame = Instant::now();
    let mut fps_counter = aceris_core::video::quick_menu::FpsCounter::new();
    let mut first_frame_logged = false;
    // Shared-storage permission is rechecked when the Activity comes back to
    // the foreground (the user answers in a system screen) and periodically
    // while the prompt is visible.
    let mut storage_checked_resumed = false;
    let mut last_storage_check = Instant::now();
    let mut observed_pause_generation = 0u64;
    let mut observed_focus_loss_generation = 0u64;
    let mut observed_window_generation = 0u64;
    let mut observed_queue_generation = 0u64;

    loop {
        let (
            window,
            queue,
            resumed,
            destroyed,
            pause_generation,
            focus_loss_generation,
            window_generation,
            queue_generation,
        ) = {
            let shared = lock(&host.shared);
            (
                shared.window,
                shared.queue,
                shared.resumed,
                shared.destroyed,
                shared.pause_generation,
                shared.focus_loss_generation,
                shared.window_generation,
                shared.queue_generation,
            )
        };
        if destroyed {
            gpu_presenter.take();
            break;
        }

        // A monotonically increasing pause generation catches quick
        // pause/resume pairs that a single resumed snapshot could miss.
        if take_pause_generation_change(&mut observed_pause_generation, pause_generation) {
            reset_after_activity_pause(
                &mut app,
                &mut pointer_scratch,
                &mut gamepad_inputs,
                &mut gpu_presenter,
                &mut gpu_window,
                &mut attempted_gpu_window,
                &mut size,
                &mut cpu_geometry_size,
                &mut next_frame,
            );
        }
        if take_focus_loss_generation_change(
            &mut observed_focus_loss_generation,
            focus_loss_generation,
        ) {
            reset_after_window_focus_loss(&mut app, &mut pointer_scratch, &mut gamepad_inputs);
        }
        if take_window_generation_change(&mut observed_window_generation, window_generation) {
            reset_after_native_window_change(
                &mut gpu_presenter,
                &mut gpu_window,
                &mut gpu_window_generation,
                &mut attempted_gpu_window,
                &mut size,
                &mut cpu_geometry_size,
                &mut next_frame,
                window_generation,
            );
        }
        if take_queue_generation_change(&mut observed_queue_generation, queue_generation) {
            reset_after_input_queue_change(&mut app, &mut pointer_scratch, &mut gamepad_inputs);
        }
        if !resumed {
            storage_checked_resumed = false;
        }

        // Follow the input queue the UI thread published.
        if queue != attached_queue || queue_generation != attached_queue_generation {
            // A replacement can reuse the same raw pointer, so both identity
            // and generation must match before keeping the existing looper link.
            // SAFETY: detaching happens on this thread before a new queue is attached.
            unsafe {
                if !attached_queue.is_null() {
                    AInputQueue_detachLooper(attached_queue.get());
                }
                if !queue.is_null() {
                    AInputQueue_attachLooper(
                        queue.get(),
                        looper,
                        LOOPER_ID_INPUT,
                        ptr::null(),
                        ptr::null_mut(),
                    );
                }
            }
            attached_queue = queue;
            attached_queue_generation = queue_generation;
        }

        // Frame pacing doubles as the looper wait, so input wakes us early.
        let wait = if resumed && !window.is_null() {
            next_frame.saturating_duration_since(Instant::now())
        } else {
            Duration::from_millis(250)
        };
        poll_looper(
            wait,
            &mut app,
            attached_queue,
            &mut pointer_scratch,
            &mut gamepad_inputs,
        );

        // Looper polling can process a pause callback. Refresh the shared
        // lifecycle state before audio or rendering so this iteration cannot
        // present another frame using the pre-poll Activity state.
        let (
            window,
            resumed,
            destroyed,
            pause_generation,
            focus_loss_generation,
            window_generation,
            queue_generation,
        ) = {
            let shared = lock(&host.shared);
            (
                shared.window,
                shared.resumed,
                shared.destroyed,
                shared.pause_generation,
                shared.focus_loss_generation,
                shared.window_generation,
                shared.queue_generation,
            )
        };
        if destroyed {
            gpu_presenter.take();
            break;
        }
        if take_pause_generation_change(&mut observed_pause_generation, pause_generation) {
            reset_after_activity_pause(
                &mut app,
                &mut pointer_scratch,
                &mut gamepad_inputs,
                &mut gpu_presenter,
                &mut gpu_window,
                &mut attempted_gpu_window,
                &mut size,
                &mut cpu_geometry_size,
                &mut next_frame,
            );
        }
        if take_focus_loss_generation_change(
            &mut observed_focus_loss_generation,
            focus_loss_generation,
        ) {
            reset_after_window_focus_loss(&mut app, &mut pointer_scratch, &mut gamepad_inputs);
        }
        if take_window_generation_change(&mut observed_window_generation, window_generation) {
            reset_after_native_window_change(
                &mut gpu_presenter,
                &mut gpu_window,
                &mut gpu_window_generation,
                &mut attempted_gpu_window,
                &mut size,
                &mut cpu_geometry_size,
                &mut next_frame,
                window_generation,
            );
        }
        if take_queue_generation_change(&mut observed_queue_generation, queue_generation) {
            reset_after_input_queue_change(&mut app, &mut pointer_scratch, &mut gamepad_inputs);
        }
        if !resumed {
            storage_checked_resumed = false;
        }

        // Pause also when the Activity is backgrounded, so queued game audio
        // cannot continue playing behind another app or after the screen closes.
        let audio_should_pause =
            !resumed || app.is_game_menu_open() || !matches!(app.screen(), Screen::Game);
        if audio_pause_state != Some(audio_should_pause) {
            if let Some(audio) = audio.as_mut() {
                match audio.set_paused(audio_should_pause) {
                    Ok(()) => {
                        audio_pause_state = Some(audio_should_pause);
                        last_audio_pause_error = None;
                    }
                    Err(message) => {
                        if last_audio_pause_error.as_deref() != Some(message.as_str()) {
                            eprintln!("Android audio pause/flush failed: {message}");
                            last_audio_pause_error = Some(message);
                        }
                    }
                }
            } else {
                audio_pause_state = Some(audio_should_pause);
            }
        }

        if resumed && !window.is_null() && Instant::now() >= next_frame {
            let now = Instant::now();
            if now.duration_since(last_gamepad_poll) >= Duration::from_millis(500) {
                last_gamepad_poll = now;
                if let Some(current) = media_monitor
                    .as_ref()
                    .and_then(AttachedMediaMonitor::connected_gamepad_ids)
                {
                    let previous_ids = connected_gamepads.as_deref().unwrap_or(&[]);
                    for id in added_gamepad_devices(previous_ids, &current) {
                        let model = media_monitor
                            .as_ref()
                            .and_then(|monitor| monitor.gamepad_model_uuid(id));
                        let identity = app.gamepad_profile_identity();
                        let mapping =
                            GamepadMapping::load_for_context(&settings_directory, model, identity);
                        let axis_settings = GamepadAxisSettings::load_for_context(
                            &settings_directory,
                            model,
                            identity,
                        );
                        gamepad_inputs.set_device_model(id, model, mapping, axis_settings);
                        if gamepad_inputs.device_model(id).is_some() {
                            android_log(
                                ANDROID_LOG_INFO,
                                &format!(
                                    "Android gamepad model profile identified (device id {id})"
                                ),
                            );
                        }
                    }
                    if let Some(previous) = connected_gamepads.as_ref() {
                        if removed_gamepad_device(previous, &current) {
                            android_log(
                                ANDROID_LOG_INFO,
                                "Android gamepad disconnected; releasing held controller input",
                            );
                            let transitions = gamepad_inputs.remove_devices_not_in(&current);
                            if !app.set_profiled_gamepad_button_mask(
                                gamepad_inputs.mapped_button_mask(),
                            ) {
                                for (keycode, pressed) in transitions {
                                    app.gamepad_key(keycode, pressed);
                                }
                            }
                            apply_gamepad_axes(
                                &mut app,
                                gamepad_inputs.current_axes(),
                                &gamepad_inputs,
                            );
                        }
                        for id in added_gamepad_devices(previous, &current) {
                            android_log(
                                ANDROID_LOG_INFO,
                                &format!("Android gamepad connected (device id {id})"),
                            );
                        }
                    }
                    let current_identity = app.gamepad_profile_identity();
                    if current_identity != loaded_gamepad_profile_identity {
                        reload_gamepad_profiles_for_identity(
                            &settings_directory,
                            &mut gamepad_inputs,
                            &current,
                            current_identity,
                        );
                        loaded_gamepad_profile_identity = current_identity;
                        android_log(
                            ANDROID_LOG_INFO,
                            "Reloaded connected Android controller profiles for active title",
                        );
                        // A title switch can happen while a physical button is held.
                        // Recompute its emulated destination using the newly loaded profiles.
                        let _ = app
                            .set_profiled_gamepad_button_mask(gamepad_inputs.mapped_button_mask());
                        apply_gamepad_axes(
                            &mut app,
                            gamepad_inputs.current_axes(),
                            &gamepad_inputs,
                        );
                    }
                    connected_gamepads = Some(current);
                }
            }
            if now.duration_since(last_media_poll) >= Duration::from_millis(500) {
                last_media_poll = now;
                let output_is_classified_as_game =
                    audio.as_ref().is_some_and(AAudioOutput::uses_game_usage);
                let detected = if output_is_classified_as_game {
                    media_monitor
                        .as_ref()
                        .and_then(AttachedMediaMonitor::external_media_active)
                        .unwrap_or(false)
                } else {
                    false
                };
                if detected != external_media_playing {
                    external_media_playing = detected;
                    app.set_external_media_playing(detected);
                    if let Some(audio) = audio.as_mut() {
                        audio.set_muted(detected);
                    }
                }
            }
            next_frame += FRAME_INTERVAL;
            if next_frame < Instant::now() {
                // Fell behind (paused or slow frame): do not run catch-up frames.
                next_frame = Instant::now() + FRAME_INTERVAL;
            }
            app.set_fps_counter_value(fps_counter.value());
            app.set_fps_frame_time(fps_counter.frame_time_ms_tenths());
            let performance_hint_started = media_monitor
                .as_ref()
                .filter(|monitor| monitor.has_performance_hint())
                .map(|_| Instant::now());
            let frame_presented = render(
                host,
                &mut app,
                &mut frame,
                &mut size,
                &mut gpu_presenter,
                &mut gpu_window,
                &mut gpu_window_generation,
                &mut attempted_gpu_window,
                &mut cpu_geometry_size,
                &mut performance_monitor,
                &gpu_pipeline_cache_directory,
                host.sdk_version,
                &gpu_backend_recovery_file,
            );
            if frame_presented
                && let (Some(monitor), Some(started)) =
                    (media_monitor.as_ref(), performance_hint_started)
            {
                monitor.report_frame_work_duration(started.elapsed());
            }
            fps_counter.record_frame(frame_presented && matches!(app.screen(), Screen::Game));
            if frame_presented && !first_frame_logged {
                first_frame_logged = true;
                android_log(ANDROID_LOG_INFO, "First application frame presented");
                // JNI is attached only after the first frame so a JNI failure
                // can never keep the launcher from appearing.
                if media_monitor.is_none() {
                    media_monitor = AttachedMediaMonitor::attach(
                        host.java_vm,
                        host.activity_global,
                        host.sdk_version,
                    );
                }
                if let Some(monitor) = media_monitor.as_ref() {
                    let root = monitor.external_storage_root();
                    if let Some(granted) = monitor.storage_access_granted(host.sdk_version) {
                        log_storage_access(granted);
                        app.set_storage_access(granted, root);
                    }
                }
                storage_checked_resumed = true;
                last_storage_check = Instant::now();
            }
            if first_frame_logged {
                let prompt_visible = matches!(app.screen(), Screen::StorageAccess);
                let recheck = !storage_checked_resumed
                    || (prompt_visible && last_storage_check.elapsed() >= Duration::from_secs(1));
                if recheck && let Some(monitor) = media_monitor.as_ref() {
                    if let Some(granted) = monitor.storage_access_granted(host.sdk_version) {
                        if prompt_visible || granted {
                            log_storage_access(granted);
                        }
                        app.set_storage_access(granted, None);
                    }
                    storage_checked_resumed = true;
                    last_storage_check = Instant::now();
                }
                if app.take_storage_access_request() {
                    let opened = media_monitor
                        .as_ref()
                        .is_some_and(|monitor| monitor.request_storage_access(host.sdk_version));
                    if opened {
                        android_log(ANDROID_LOG_INFO, "Opened the storage permission screen");
                    } else {
                        android_log(
                            ANDROID_LOG_ERROR,
                            "Could not open the Android storage permission screen",
                        );
                    }
                }
            }
            if frame_presented
                && !audio_initialization_attempted
                && matches!(app.screen(), Screen::Game)
            {
                audio_initialization_attempted = true;
                eprintln!("Aceris Android: opening optional AAudio output after first game frame");
                audio = AAudioOutput::open();
                if audio.is_none() {
                    app.set_audio_summary("AAudio indisponível".to_owned());
                    eprintln!(
                        "Aceris Android: AAudio unavailable; game audio remains disabled, UI/emulation continue"
                    );
                } else {
                    app.set_audio_summary("AAudio ativo; aguardando escrita".to_owned());
                    if media_monitor.is_none() {
                        media_monitor = AttachedMediaMonitor::attach(
                            host.java_vm,
                            host.activity_global,
                            host.sdk_version,
                        );
                    }
                    if let Some(monitor) = media_monitor.as_ref() {
                        monitor.set_volume_control_stream();
                    }
                    let media_detection_available =
                        audio.as_ref().is_some_and(AAudioOutput::uses_game_usage)
                            && media_monitor.is_some();
                    app.set_external_media_detection_available(media_detection_available);
                }
            }
            let samples = app.take_audio();
            if let Some(audio) = audio.as_mut() {
                audio.feed(&samples);
                if last_audio_diagnostic_update.elapsed() >= Duration::from_secs(1) {
                    let summary = audio.take_diagnostic_summary();
                    app.set_audio_summary(summary.clone());
                    eprintln!("Aceris Android audio: {summary}");
                    last_audio_diagnostic_update = Instant::now();
                }
            }
            app.recycle_audio_buffer(samples);
        }
    }

    // SAFETY: final detach on the thread that attached.
    unsafe {
        if !attached_queue.is_null() {
            AInputQueue_detachLooper(attached_queue.get());
        }
    }
    lock(&host.shared).looper = Raw::default();
}

/// Waits up to `timeout` for looper events and drains pending input.
#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn input_queue_generation_detects_replacement_when_the_native_handle_is_reused() {
        let mut shared = Shared::default();
        let queue = Raw(0x2345);
        let mut observed = shared.queue_generation;

        assert!(!take_queue_generation_change(
            &mut observed,
            shared.queue_generation
        ));
        shared.queue = queue;
        shared.queue_generation = shared.queue_generation.wrapping_add(1);
        assert!(take_queue_generation_change(
            &mut observed,
            shared.queue_generation
        ));

        shared.queue = Raw::default();
        shared.queue_generation = shared.queue_generation.wrapping_add(1);
        shared.queue = queue;
        shared.queue_generation = shared.queue_generation.wrapping_add(1);
        assert_eq!(shared.queue, queue);
        assert!(take_queue_generation_change(
            &mut observed,
            shared.queue_generation
        ));
        assert!(!take_queue_generation_change(
            &mut observed,
            shared.queue_generation
        ));
    }

    #[test]
    fn native_window_identity_changes_when_generation_changes_but_pointer_is_reused() {
        let window = Raw(0x1234);
        assert!(!native_window_identity_changed(window, 8, window, 8));
        assert!(native_window_identity_changed(window, 8, window, 10));
        assert!(native_window_identity_changed(window, 8, Raw(0x5678), 8));
    }

    #[test]
    fn window_generation_detects_recreation_even_when_the_native_handle_is_reused() {
        let mut shared = Shared::default();
        let reused_window_handle = Raw(0x1234);
        let mut observed = shared.window_generation;

        assert!(!take_window_generation_change(
            &mut observed,
            shared.window_generation
        ));

        shared.window = reused_window_handle;
        shared.window_generation = shared.window_generation.wrapping_add(1);
        assert!(take_window_generation_change(
            &mut observed,
            shared.window_generation
        ));

        shared.window = Raw::default();
        shared.window_generation = shared.window_generation.wrapping_add(1);
        shared.window = reused_window_handle;
        shared.window_generation = shared.window_generation.wrapping_add(1);

        assert_eq!(shared.window, reused_window_handle);
        assert!(take_window_generation_change(
            &mut observed,
            shared.window_generation
        ));
        assert!(!take_window_generation_change(
            &mut observed,
            shared.window_generation
        ));
    }

    #[test]
    fn focus_loss_generation_detects_loss_even_when_focus_returns_before_poll_returns() {
        let mut observed = 0;
        let mut current = 0;

        assert!(!take_focus_loss_generation_change(&mut observed, current));
        current = current.wrapping_add(1);
        // The window may regain focus before the app thread polls shared state;
        // the generation still guarantees that held input is released.
        assert!(take_focus_loss_generation_change(&mut observed, current));
        assert!(!take_focus_loss_generation_change(&mut observed, current));
    }

    #[test]
    fn pause_generation_detects_pause_even_when_activity_resumes_before_poll_returns() {
        let mut shared = Shared::default();
        let mut observed = 0;

        assert!(!take_pause_generation_change(
            &mut observed,
            shared.pause_generation
        ));

        shared.resumed = false;
        shared.pause_generation = shared.pause_generation.wrapping_add(1);
        shared.resumed = true;

        assert!(shared.resumed, "the test models a completed rapid resume");
        assert!(take_pause_generation_change(
            &mut observed,
            shared.pause_generation
        ));
        assert!(!take_pause_generation_change(
            &mut observed,
            shared.pause_generation
        ));
    }
}

fn poll_looper(
    timeout: Duration,
    app: &mut App,
    queue: Raw,
    pointer_scratch: &mut Vec<Pointer>,
    gamepad_inputs: &mut AndroidGamepadInputs,
) {
    let mut first = true;
    loop {
        let millis = if first {
            c_int::try_from(timeout.as_millis()).unwrap_or(c_int::MAX)
        } else {
            0
        };
        first = false;
        let mut fd = 0;
        let mut events = 0;
        let mut data = ptr::null_mut();
        // SAFETY: out-pointers are valid locals; the looper was prepared on this thread.
        let result = unsafe { ALooper_pollOnce(millis, &mut fd, &mut events, &mut data) };
        if result < 0 {
            // Timeout, wake or error: nothing more to drain.
            break;
        }
        if result == LOOPER_ID_INPUT && !queue.is_null() {
            drain_input(queue, app, pointer_scratch, gamepad_inputs);
        }
    }
}

fn drain_input(
    queue: Raw,
    app: &mut App,
    pointer_scratch: &mut Vec<Pointer>,
    gamepad_inputs: &mut AndroidGamepadInputs,
) {
    loop {
        let mut event = ptr::null_mut();
        // SAFETY: the queue stays valid while attached on this thread.
        let status = unsafe { AInputQueue_getEvent(queue.get(), &mut event) };
        if status < 0 || event.is_null() {
            break;
        }
        // SAFETY: `event` was just returned by the queue and is finished exactly once.
        unsafe {
            if AInputQueue_preDispatchEvent(queue.get(), event) != 0 {
                continue;
            }
            let handled = match AInputEvent_getType(event) {
                INPUT_EVENT_TYPE_KEY => handle_key(event, app, gamepad_inputs),
                INPUT_EVENT_TYPE_MOTION => {
                    handle_motion(event, app, pointer_scratch, gamepad_inputs);
                    true
                }
                _ => false,
            };
            AInputQueue_finishEvent(queue.get(), event, c_int::from(handled));
        }
    }
}

#[derive(Default)]
struct AndroidGamepadDeviceState {
    pressed_keys: BTreeSet<i32>,
    axes: [f32; 4],
    last_activity: u64,
}

/// Keeps each Android controller independent until inputs are aggregated.
/// Digital buttons use reference-count semantics; analog input follows the
/// most recently active non-neutral controller (the 3DS has one Circle Pad).
#[derive(Default)]
struct AndroidGamepadInputs {
    devices: BTreeMap<i32, AndroidGamepadDeviceState>,
    model_profiles: BTreeMap<i32, Option<[u8; 16]>>,
    mappings: BTreeMap<i32, GamepadMapping>,
    axis_settings: BTreeMap<i32, GamepadAxisSettings>,
    activity: u64,
}

impl AndroidGamepadInputs {
    fn key_event(&mut self, device_id: i32, keycode: i32, pressed: bool) -> Option<bool> {
        let was_held = self
            .devices
            .values()
            .any(|device| device.pressed_keys.contains(&keycode));
        let device = self.devices.entry(device_id).or_default();
        if pressed {
            device.pressed_keys.insert(keycode);
        } else {
            device.pressed_keys.remove(&keycode);
        }
        let is_held = self
            .devices
            .values()
            .any(|device| device.pressed_keys.contains(&keycode));
        (was_held != is_held).then_some(is_held)
    }

    fn motion_event(&mut self, device_id: i32, axes: [f32; 4]) -> [f32; 4] {
        self.activity = self.activity.wrapping_add(1);
        let device = self.devices.entry(device_id).or_default();
        device.axes = axes.map(|value| if value.is_finite() { value } else { 0.0 });
        device.last_activity = self.activity;
        self.current_axes()
    }

    fn current_axes_with_settings(&self) -> ([f32; 4], Option<GamepadAxisSettings>) {
        let stick = self
            .devices
            .iter()
            .filter(|(_, device)| device.axes[0].abs() > 0.001 || device.axes[1].abs() > 0.001)
            .max_by_key(|(_, device)| device.last_activity);
        let stick_axes = stick
            .map(|(_, device)| [device.axes[0], device.axes[1]])
            .unwrap_or([0.0; 2]);
        let axis_settings =
            stick.and_then(|(device_id, _)| self.axis_settings.get(device_id).copied());
        // Triggers are independent buttons: combine their raw values across
        // controllers; each controller's mapping is applied separately below.
        let left = self
            .devices
            .values()
            .map(|device| device.axes[2])
            .fold(0.0_f32, f32::max);
        let right = self
            .devices
            .values()
            .map(|device| device.axes[3])
            .fold(0.0_f32, f32::max);
        ([stick_axes[0], stick_axes[1], left, right], axis_settings)
    }

    fn current_axes(&self) -> [f32; 4] {
        self.current_axes_with_settings().0
    }

    fn set_device_model(
        &mut self,
        device_id: i32,
        model: Option<[u8; 16]>,
        mapping: GamepadMapping,
        axis_settings: GamepadAxisSettings,
    ) {
        self.model_profiles.insert(device_id, model);
        self.mappings.insert(device_id, mapping);
        self.axis_settings.insert(device_id, axis_settings);
    }

    fn mapped_button_mask(&self) -> u32 {
        self.devices
            .iter()
            .filter_map(|(device_id, device)| {
                self.mappings.get(device_id).map(|mapping| {
                    mapping.mask_from_pressed(|control| {
                        let digital = device.pressed_keys.iter().any(|keycode| {
                            crate::app::gamepad_control_from_android_keycode(*keycode)
                                == Some(control)
                        });
                        let analog_trigger = match control {
                            aceris_core::input_mapping::GamepadControl::LeftTrigger => {
                                device.axes[2].is_finite() && device.axes[2].clamp(0.0, 1.0) >= 0.5
                            }
                            aceris_core::input_mapping::GamepadControl::RightTrigger => {
                                device.axes[3].is_finite() && device.axes[3].clamp(0.0, 1.0) >= 0.5
                            }
                            _ => false,
                        };
                        digital || analog_trigger
                    })
                })
            })
            .fold(0, |mask, device_mask| mask | device_mask)
    }

    #[cfg(test)]
    fn device_mapping(&self, device_id: i32) -> Option<GamepadMapping> {
        self.mappings.get(&device_id).copied()
    }

    #[cfg(test)]
    fn device_axis_settings(&self, device_id: i32) -> Option<GamepadAxisSettings> {
        self.axis_settings.get(&device_id).copied()
    }

    fn device_model(&self, device_id: i32) -> Option<[u8; 16]> {
        self.model_profiles.get(&device_id).copied().flatten()
    }

    fn remove_device(&mut self, device_id: i32) -> Vec<(i32, bool)> {
        self.model_profiles.remove(&device_id);
        self.mappings.remove(&device_id);
        self.axis_settings.remove(&device_id);
        let Some(removed) = self.devices.remove(&device_id) else {
            return Vec::new();
        };
        removed
            .pressed_keys
            .into_iter()
            .filter(|keycode| {
                !self
                    .devices
                    .values()
                    .any(|device| device.pressed_keys.contains(keycode))
            })
            .map(|keycode| (keycode, false))
            .collect()
    }

    fn remove_devices_not_in(&mut self, connected: &[i32]) -> Vec<(i32, bool)> {
        let removed: Vec<i32> = self
            .devices
            .keys()
            .copied()
            .filter(|id| !connected.contains(id))
            .collect();
        let mut transitions = Vec::new();
        for id in removed {
            transitions.extend(self.remove_device(id));
        }
        transitions
    }

    fn clear(&mut self) {
        self.devices.clear();
        self.model_profiles.clear();
        self.mappings.clear();
        self.axis_settings.clear();
        self.activity = 0;
    }
}

fn reload_gamepad_profiles_for_identity(
    settings_directory: &Path,
    gamepads: &mut AndroidGamepadInputs,
    connected_ids: &[i32],
    identity: Option<aceris_core::GameIdentity>,
) {
    for id in connected_ids {
        let model = gamepads.device_model(*id);
        let mapping = GamepadMapping::load_for_context(settings_directory, model, identity);
        let axis_settings =
            GamepadAxisSettings::load_for_context(settings_directory, model, identity);
        gamepads.set_device_model(*id, model, mapping, axis_settings);
    }
}

fn apply_gamepad_axes(app: &mut App, axes: [f32; 4], gamepads: &AndroidGamepadInputs) {
    let (_, axis_settings) = gamepads.current_axes_with_settings();
    if let Some(settings) = axis_settings {
        app.set_profiled_gamepad_axes(axes[0], axes[1], settings);
    } else {
        app.set_gamepad_axes(axes[0], axes[1]);
    }
    if !app.set_profiled_gamepad_button_mask(gamepads.mapped_button_mask()) {
        app.set_gamepad_triggers(axes[2], axes[3]);
    }
}

/// # Safety
/// `event` must be a live key event.
unsafe fn handle_key(
    event: *mut c_void,
    app: &mut App,
    gamepads: &mut AndroidGamepadInputs,
) -> bool {
    // SAFETY: caller guarantees a key event.
    // `AKeyEvent_getUnicodeChar` is not part of the NDK: referencing it made
    // `libaceris_android.so` fail to load (`dlopen failed: cannot locate symbol`)
    // and the app closed before the first frame. Characters are derived from
    // the key code and meta state instead.
    let (source, device_id, action, code, meta) = unsafe {
        (
            AInputEvent_getSource(event as *const c_void) as u32,
            AInputEvent_getDeviceId(event as *const c_void),
            AKeyEvent_getAction(event),
            AKeyEvent_getKeyCode(event),
            AKeyEvent_getMetaState(event),
        )
    };
    let gamepad_source = is_gamepad_key_source(source);
    match action {
        KEY_ACTION_DOWN => {
            let mut handled = if gamepad_source {
                let transition = gamepads.key_event(device_id, code, true);
                if app.set_profiled_gamepad_button_mask(gamepads.mapped_button_mask()) {
                    true
                } else if let Some(pressed) = transition {
                    app.gamepad_key(code, pressed)
                } else {
                    true
                }
            } else {
                app.key(code, true)
            };
            if let Some(character) = character_from_keycode(code, meta) {
                handled |= app.text_input(character);
            }
            handled
        }
        KEY_ACTION_UP => {
            if gamepad_source {
                let transition = gamepads.key_event(device_id, code, false);
                if app.set_profiled_gamepad_button_mask(gamepads.mapped_button_mask()) {
                    true
                } else if let Some(pressed) = transition {
                    app.gamepad_key(code, pressed)
                } else {
                    true
                }
            } else {
                app.key(code, false)
            }
        }
        _ => false,
    }
}

/// Printable character typed by a hardware keyboard key, if any.
///
/// Covers the characters the library search accepts (letters, digits and a
/// few punctuation keys); other keys only act through [`App::key`].
fn character_from_keycode(code: i32, meta: i32) -> Option<char> {
    const AKEYCODE_0: i32 = 7;
    const AKEYCODE_9: i32 = 16;
    const AKEYCODE_A: i32 = 29;
    const AKEYCODE_Z: i32 = 54;
    const AKEYCODE_NUMPAD_0: i32 = 144;
    const AKEYCODE_NUMPAD_9: i32 = 153;
    let shift = meta & META_SHIFT_ON != 0;
    let caps = meta & META_CAPS_LOCK_ON != 0;
    let character = match code {
        AKEYCODE_A..=AKEYCODE_Z => {
            let letter = char::from(b'a' + (code - AKEYCODE_A) as u8);
            if shift != caps {
                letter.to_ascii_uppercase()
            } else {
                letter
            }
        }
        AKEYCODE_0..=AKEYCODE_9 if !shift => char::from(b'0' + (code - AKEYCODE_0) as u8),
        AKEYCODE_NUMPAD_0..=AKEYCODE_NUMPAD_9 => {
            char::from(b'0' + (code - AKEYCODE_NUMPAD_0) as u8)
        }
        55 => ',',
        56 => '.',
        62 => ' ',
        69 if shift => '_',
        69 => '-',
        70 if shift => '+',
        70 => '=',
        75 => '\'',
        76 => '/',
        _ => return None,
    };
    Some(character)
}

fn is_gamepad_key_source(source: u32) -> bool {
    source & INPUT_SOURCE_GAMEPAD == INPUT_SOURCE_GAMEPAD
        || source & INPUT_SOURCE_DPAD == INPUT_SOURCE_DPAD
}

fn is_joystick_source(source: u32) -> bool {
    source & INPUT_SOURCE_CLASS_MASK == INPUT_SOURCE_CLASS_JOYSTICK
}

fn is_gamepad_device_sources(sources: i32) -> bool {
    let sources = sources as u32;
    is_gamepad_key_source(sources) || is_joystick_source(sources)
}

fn removed_gamepad_device(previous: &[i32], current: &[i32]) -> bool {
    previous.iter().any(|id| !current.contains(id))
}

fn added_gamepad_devices(previous: &[i32], current: &[i32]) -> Vec<i32> {
    current
        .iter()
        .copied()
        .filter(|id| !previous.contains(id))
        .collect()
}

/// # Safety
/// `event` must be a live motion event.
unsafe fn handle_motion(
    event: *mut c_void,
    app: &mut App,
    pointers: &mut Vec<Pointer>,
    gamepads: &mut AndroidGamepadInputs,
) {
    // SAFETY: caller guarantees a motion event; indices stay below the pointer count.
    let (source, device_id, action, count) = unsafe {
        (
            AInputEvent_getSource(event as *const c_void) as u32,
            AInputEvent_getDeviceId(event as *const c_void),
            AMotionEvent_getAction(event),
            AMotionEvent_getPointerCount(event),
        )
    };

    // Physical joysticks arrive as motion events, separate from touchscreen
    // pointers. Use the primary stick only; digital gamepad buttons continue
    // through the key-event path above.
    if is_joystick_source(source) {
        pointers.clear();
        match action & MOTION_ACTION_MASK {
            MOTION_ACTION_MOVE => {
                // SAFETY: joystick motion events expose at least one axis sample.
                let (x, y, left_trigger, right_trigger) = unsafe {
                    (
                        AMotionEvent_getAxisValue(event, MOTION_AXIS_X, 0),
                        AMotionEvent_getAxisValue(event, MOTION_AXIS_Y, 0),
                        AMotionEvent_getAxisValue(event, MOTION_AXIS_LTRIGGER, 0),
                        AMotionEvent_getAxisValue(event, MOTION_AXIS_RTRIGGER, 0),
                    )
                };
                // SAFETY: same event, secondary stick axes (0 when absent).
                let (rx, ry) = unsafe {
                    (
                        AMotionEvent_getAxisValue(event, MOTION_AXIS_Z, 0),
                        AMotionEvent_getAxisValue(event, MOTION_AXIS_RZ, 0),
                    )
                };
                app.set_c_stick_axes(rx, ry);
                let axes = gamepads.motion_event(device_id, [x, y, left_trigger, right_trigger]);
                apply_gamepad_axes(app, axes, gamepads);
            }
            MOTION_ACTION_CANCEL => {
                let transitions = gamepads.remove_device(device_id);
                if !app.set_profiled_gamepad_button_mask(gamepads.mapped_button_mask()) {
                    for (keycode, pressed) in transitions {
                        app.gamepad_key(keycode, pressed);
                    }
                }
                apply_gamepad_axes(app, gamepads.current_axes(), gamepads);
            }
            _ => {}
        }
        return;
    }

    pointers.clear();
    match action & MOTION_ACTION_MASK {
        MOTION_ACTION_CANCEL => {
            app.cancel_pointers();
            return;
        }
        // Mouse/stylus hover and wheel events are not touches: treating them
        // as pointers skipped the opening and pressed buttons on their own.
        MOTION_ACTION_HOVER_MOVE
        | MOTION_ACTION_SCROLL
        | MOTION_ACTION_HOVER_ENTER
        | MOTION_ACTION_HOVER_EXIT => return,
        _ => {}
    }

    // SAFETY: the pointer indices are bounded by AMotionEvent_getPointerCount.
    unsafe {
        pointers.extend((0..count).map(|index| Pointer {
            id: AMotionEvent_getPointerId(event, index),
            x: AMotionEvent_getX(event, index),
            y: AMotionEvent_getY(event, index),
        }));
    }

    let pointer_index =
        ((action & MOTION_ACTION_POINTER_INDEX_MASK) >> MOTION_ACTION_POINTER_INDEX_SHIFT) as usize;
    match action & MOTION_ACTION_MASK {
        MOTION_ACTION_UP | MOTION_ACTION_POINTER_UP => {
            // The lifted pointer is still listed in the event; remove it in
            // place so this high-frequency path does not allocate a second Vec.
            if pointer_index < pointers.len() {
                pointers.remove(pointer_index);
            }
            app.set_pointers(pointers);
        }
        _ => app.set_pointers(pointers),
    }
}

/// Steps the app and presents its RGBA frame through the GPU when available.
fn render(
    host: &Host,
    app: &mut App,
    frame: &mut Vec<u8>,
    size: &mut (u32, u32),
    gpu_presenter: &mut Option<AndroidGpuPresenter>,
    gpu_window: &mut Raw,
    gpu_window_generation: &mut u64,
    attempted_gpu_window: &mut Raw,
    cpu_geometry_size: &mut (u32, u32),
    performance_monitor: &mut Option<FramePerformanceMonitor>,
    cache_directory: &Path,
    sdk_version: i32,
    recovery_file: &Path,
) -> bool {
    let frame_started = performance_monitor.as_ref().map(|_| Instant::now());
    // Holding the lock keeps the window alive: `on_window_destroyed` takes it
    // before releasing the reference.
    let shared = lock(&host.shared);
    let window = shared.window;
    let window_generation = shared.window_generation;
    if !shared.resumed || window.is_null() {
        app.set_pica_vertex_compute_template(None);
        *gpu_window_generation = window_generation;
        gpu_presenter.take();
        *gpu_window = Raw::default();
        *attempted_gpu_window = Raw::default();
        *size = (0, 0);
        *cpu_geometry_size = (0, 0);
        return false;
    }
    if native_window_identity_changed(
        *gpu_window,
        *gpu_window_generation,
        window,
        window_generation,
    ) {
        // A new generation can reuse the same raw pointer, so pointer equality
        // alone is not enough to establish that the WGPU surface is still valid.
        app.set_pica_vertex_compute_template(None);
        gpu_presenter.take();
        *gpu_window = window;
        *gpu_window_generation = window_generation;
        *attempted_gpu_window = Raw::default();
        *size = (0, 0);
        *cpu_geometry_size = (0, 0);
    }

    // SAFETY: `window` is valid while the shared lock is held. The GPU
    // presenter acquires an additional reference before this lock is released.
    unsafe {
        let width = ANativeWindow_getWidth(window.get()).max(0) as u32;
        let height = ANativeWindow_getHeight(window.get()).max(0) as u32;
        if width == 0 || height == 0 {
            return false;
        }
        if (width, height) != *size {
            app.resize(width, height);
            *size = (width, height);
        }
        let emulation_started = performance_monitor.as_ref().map(|_| Instant::now());
        app.step_into(frame);
        let emulation_elapsed = emulation_started
            .map(|started| started.elapsed())
            .unwrap_or_default();
        if frame.is_empty() {
            record_performance_sample(
                performance_monitor,
                app,
                frame_started,
                emulation_elapsed,
                None,
                false,
                false,
            );
            return false;
        }

        let presentation_started = performance_monitor.as_ref().map(|_| Instant::now());

        // The launcher (including the startup animation and library) uses the
        // original ANativeWindow CPU presenter. Host GPU initialization is not
        // required to display the UI, so a device-driver failure must not keep
        // the application from opening. Initialize the optional WGPU presenter
        // only after a guest game is running.
        let game_session_active = matches!(
            app.screen(),
            Screen::Game | Screen::GameMenu | Screen::GameMenuConfirm { .. }
        );
        if !game_session_active {
            app.set_pica_vertex_compute_template(None);
            gpu_presenter.take();
            *attempted_gpu_window = Raw::default();
        } else if gpu_presenter.is_none() && *attempted_gpu_window != window {
            *attempted_gpu_window = window;
            app.set_pica_vertex_compute_template(None);
            *gpu_presenter = create_android_gpu_presenter(
                window.get(),
                width,
                height,
                sdk_version,
                cache_directory,
                recovery_file,
            );

            // Opt-in only: the current PICA compute path still performs a synchronous
            // readback for every draw, so CPU remains the default on Android.
            let settings_directory = recovery_file.parent().unwrap_or_else(|| Path::new("."));
            let compute_config = std::fs::read_to_string(
                settings_directory.join("pica_vertex_compute.cfg"),
            )
            .unwrap_or_default();
            if crate::app::pica_vertex_compute_enabled_from_config(&compute_config) {
                if let Some(presenter) = gpu_presenter
                    .as_ref()
                    .and_then(|gpu| gpu.presenter.as_ref())
                {
                    app.set_pica_vertex_compute_template(Some(PicaVertexComputeExecutor::new(
                        presenter.device_handle(),
                        presenter.queue_handle(),
                    )));
                    eprintln!(
                        "Experimental Android PICA vertex compute enabled (synchronous readback)"
                    );
                } else {
                    eprintln!(
                        "Android PICA vertex compute requested, but no GPU presenter is available; using CPU"
                    );
                }
            }
        }

        let gpu_result = if game_session_active {
            gpu_presenter.as_mut().map(|gpu| {
                gpu.presenter
                    .as_mut()
                    .expect("Android GPU presenter is present while its owner is alive")
                    .present_rgba_with_status(frame, width, height)
            })
        } else {
            None
        };
        match gpu_result {
            Some(Ok(true)) => {
                let _ = std::fs::remove_file(recovery_file);
                record_performance_sample(
                    performance_monitor,
                    app,
                    frame_started,
                    emulation_elapsed,
                    presentation_started,
                    true,
                    true,
                );
                return true;
            }
            Some(Ok(false)) => {
                // A transient timeout/occlusion is not a device failure. Do not
                // count it as a presented frame or clear the recovery marker.
                record_performance_sample(
                    performance_monitor,
                    app,
                    frame_started,
                    emulation_elapsed,
                    presentation_started,
                    false,
                    false,
                );
                return false;
            }
            Some(Err(error)) => {
                eprintln!("Android GPU surface lost; switching to CPU presentation: {error}");
                gpu_presenter.take();
                app.set_pica_vertex_compute_template(None);
            }
            None => {}
        }

        // The original RGBA ANativeWindow path remains the fallback.
        if *cpu_geometry_size != (width, height) {
            if ANativeWindow_setBuffersGeometry(window.get(), 0, 0, WINDOW_FORMAT_RGBA_8888) != 0 {
                eprintln!("ANativeWindow could not select RGBA_8888 fallback buffers");
                record_performance_sample(
                    performance_monitor,
                    app,
                    frame_started,
                    emulation_elapsed,
                    presentation_started,
                    false,
                    false,
                );
                return false;
            }
            *cpu_geometry_size = (width, height);
        }
        let mut buffer = NativeWindowBuffer {
            width: 0,
            height: 0,
            stride: 0,
            format: 0,
            bits: ptr::null_mut(),
            reserved: [0; 6],
        };
        if ANativeWindow_lock(window.get(), &mut buffer, ptr::null_mut()) != 0 {
            android_log(
                ANDROID_LOG_ERROR,
                "ANativeWindow_lock failed for CPU presentation",
            );
            record_performance_sample(
                performance_monitor,
                app,
                frame_started,
                emulation_elapsed,
                presentation_started,
                false,
                false,
            );
            return false;
        }
        copy_frame(frame, width, height, &buffer);
        let presented = ANativeWindow_unlockAndPost(window.get()) == 0;
        record_performance_sample(
            performance_monitor,
            app,
            frame_started,
            emulation_elapsed,
            presentation_started,
            presented,
            false,
        );
        presented
    }
}

/// Records timing only when the optional Android diagnostics switch is enabled.
fn record_performance_sample(
    monitor: &mut Option<FramePerformanceMonitor>,
    app: &mut App,
    frame_started: Option<Instant>,
    emulation_elapsed: Duration,
    presentation_started: Option<Instant>,
    presented: bool,
    gpu_presented: bool,
) {
    let (Some(monitor), Some(frame_started)) = (monitor.as_mut(), frame_started) else {
        return;
    };
    let presentation_elapsed = presentation_started
        .map(|started| started.elapsed())
        .unwrap_or_default();
    if let Some(report) = monitor.record(
        frame_started.elapsed(),
        emulation_elapsed,
        presentation_elapsed,
        presented,
        gpu_presented,
    ) {
        let summary = report.to_string();
        app.set_performance_summary(summary.clone());
        eprintln!("Aceris Android performance: {summary}");
    }
}

/// Copies an RGBA frame into a locked window buffer row by row.
///
/// # Safety
/// `buffer.bits` must point to `buffer.height` rows of `buffer.stride` RGBA
/// pixels, as returned by `ANativeWindow_lock`.
unsafe fn copy_frame(frame: &[u8], width: u32, height: u32, buffer: &NativeWindowBuffer) {
    if buffer.bits.is_null() || buffer.stride <= 0 {
        return;
    }
    let rows = height.min(buffer.height.max(0) as u32) as usize;
    let columns = width.min(buffer.width.max(0) as u32) as usize;
    let stride = buffer.stride as usize;
    let stride_bytes = stride * 4;

    // A tightly packed native buffer can be copied with one bulk operation.
    // Keep the row-wise path below for padded or clipped buffers.
    if buffer.width == width as i32
        && buffer.height == height as i32
        && stride == width as usize
        && let Some(byte_len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
        && frame.len() >= byte_len
    {
        // SAFETY: the exact-size check guarantees both slices cover byte_len bytes.
        unsafe {
            ptr::copy_nonoverlapping(frame.as_ptr(), buffer.bits.cast::<u8>(), byte_len);
        }
        return;
    }

    for row in 0..rows {
        let source = &frame[row * width as usize * 4..][..columns * 4];
        // SAFETY: each destination row lies inside the locked buffer.
        unsafe {
            let destination = buffer.bits.cast::<u8>().add(row * stride_bytes);
            ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len());
        }
    }
}

#[cfg(test)]
mod gamepad_source_tests {
    use super::*;

    #[test]
    fn two_gamepads_keep_shared_buttons_held_until_both_release() {
        let mut inputs = AndroidGamepadInputs::default();
        assert_eq!(inputs.key_event(10, 96, true), Some(true));
        assert_eq!(inputs.key_event(11, 96, true), None);
        assert_eq!(inputs.key_event(10, 96, false), None);
        assert_eq!(inputs.key_event(11, 96, false), Some(false));
    }

    #[test]
    fn disconnect_releases_only_keys_not_held_by_another_gamepad() {
        let mut inputs = AndroidGamepadInputs::default();
        inputs.key_event(10, 96, true);
        inputs.key_event(10, 97, true);
        inputs.key_event(11, 96, true);
        assert_eq!(inputs.remove_device(10), vec![(97, false)]);
        assert_eq!(inputs.key_event(11, 96, false), Some(false));
    }

    #[test]
    fn analog_input_falls_back_when_active_gamepad_disconnects() {
        let mut inputs = AndroidGamepadInputs::default();
        assert_eq!(
            inputs.motion_event(10, [0.7, 0.0, 0.0, 0.0]),
            [0.7, 0.0, 0.0, 0.0]
        );
        assert_eq!(
            inputs.motion_event(11, [0.0, -0.8, 0.0, 0.0]),
            [0.0, -0.8, 0.0, 0.0]
        );
        inputs.remove_device(11);
        assert_eq!(inputs.current_axes(), [0.7, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn triggers_from_separate_gamepads_are_combined_independently() {
        let mut inputs = AndroidGamepadInputs::default();
        inputs.motion_event(10, [0.0, 0.0, 0.8, 0.0]);
        inputs.motion_event(11, [0.0, 0.0, 0.0, 0.9]);
        assert_eq!(inputs.current_axes(), [0.0, 0.0, 0.8, 0.9]);
        inputs.remove_device(10);
        assert_eq!(inputs.current_axes(), [0.0, 0.0, 0.0, 0.9]);
    }

    #[test]
    fn inventory_removal_preserves_other_gamepad_state() {
        let mut inputs = AndroidGamepadInputs::default();
        inputs.key_event(10, 96, true);
        inputs.key_event(11, 97, true);
        assert_eq!(inputs.remove_devices_not_in(&[11]), vec![(96, false)]);
        assert_eq!(inputs.key_event(11, 97, false), Some(false));
    }

    #[test]
    fn mapped_button_mask_uses_each_controllers_own_profile() {
        let mut inputs = AndroidGamepadInputs::default();
        let mut first = GamepadMapping::default();
        first.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::B),
        );
        let mut second = GamepadMapping::default();
        second.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::X),
        );
        inputs.set_device_model(1, None, first, GamepadAxisSettings::default());
        inputs.set_device_model(2, None, second, GamepadAxisSettings::default());
        inputs.key_event(1, 96, true);
        inputs.key_event(2, 96, true);

        assert_eq!(
            inputs.mapped_button_mask(),
            aceris_core::input::pad::B | aceris_core::input::pad::X
        );
        inputs.key_event(1, 96, false);
        assert_eq!(inputs.mapped_button_mask(), aceris_core::input::pad::X);
    }

    #[test]
    fn active_stick_uses_its_own_axis_profile() {
        let mut inputs = AndroidGamepadInputs::default();
        let mut inverted = GamepadAxisSettings::default();
        inverted.set_invert_x(true);
        inputs.set_device_model(3, None, GamepadMapping::default(), inverted);
        inputs.set_device_model(
            4,
            None,
            GamepadMapping::default(),
            GamepadAxisSettings::default(),
        );
        inputs.motion_event(3, [0.7, 0.0, 0.0, 0.0]);
        let (axes, settings) = inputs.current_axes_with_settings();
        assert_eq!(axes[0], 0.7);
        assert_eq!(settings, Some(inverted));
        inputs.motion_event(4, [-0.4, 0.0, 0.0, 0.0]);
        let (axes, settings) = inputs.current_axes_with_settings();
        assert_eq!(axes[0], -0.4);
        assert_eq!(settings, Some(GamepadAxisSettings::default()));
    }

    #[test]
    fn analog_trigger_uses_the_profile_of_its_own_controller() {
        let mut inputs = AndroidGamepadInputs::default();
        let mut mapping = GamepadMapping::default();
        mapping.set_target(
            aceris_core::input_mapping::GamepadControl::LeftTrigger,
            Some(aceris_core::input_mapping::PadButton::ZL),
        );
        inputs.set_device_model(7, None, mapping, GamepadAxisSettings::default());
        inputs.motion_event(7, [0.0, 0.0, 0.8, 0.0]);
        assert_eq!(inputs.mapped_button_mask(), aceris_core::input::pad::ZL);
        inputs.motion_event(7, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(inputs.mapped_button_mask(), 0);
    }

    #[test]
    fn controller_mapping_and_axis_settings_are_isolated_per_device() {
        let mut inputs = AndroidGamepadInputs::default();
        let mut first_mapping = GamepadMapping::default();
        first_mapping.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::B),
        );
        let mut second_mapping = GamepadMapping::default();
        second_mapping.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::X),
        );
        let mut first_axes = GamepadAxisSettings::default();
        first_axes.set_invert_x(true);
        let second_axes = GamepadAxisSettings::default();
        inputs.set_device_model(10, None, first_mapping, first_axes);
        inputs.set_device_model(11, None, second_mapping, second_axes);

        assert_eq!(inputs.device_mapping(10), Some(first_mapping));
        assert_eq!(inputs.device_mapping(11), Some(second_mapping));
        assert_eq!(inputs.device_axis_settings(10), Some(first_axes));
        assert_eq!(inputs.device_axis_settings(11), Some(second_axes));
        inputs.remove_device(10);
        assert_eq!(inputs.device_mapping(10), None);
        assert_eq!(inputs.device_axis_settings(10), None);
        assert_eq!(inputs.device_mapping(11), Some(second_mapping));
    }

    #[test]
    fn model_profiles_are_isolated_and_removed_with_their_device() {
        let mut inputs = AndroidGamepadInputs::default();
        let first = gamepad_model_uuid(0x045e, 0x028e);
        let second = gamepad_model_uuid(0x046d, 0xc216);
        inputs.set_device_model(10, first);
        inputs.set_device_model(11, second);

        assert_eq!(inputs.device_model(10), first);
        assert_eq!(inputs.device_model(11), second);
        inputs.remove_device(10);
        assert_eq!(inputs.device_model(10), None);
        assert_eq!(inputs.device_model(11), second);
    }

    #[test]
    fn unknown_gamepad_model_keeps_global_profile_fallback() {
        let mut inputs = AndroidGamepadInputs::default();
        inputs.set_device_model(12, None);
        assert_eq!(inputs.device_model(12), None);
    }

    #[test]
    fn clear_discards_all_controller_contributions() {
        let mut inputs = AndroidGamepadInputs::default();
        inputs.key_event(10, 96, true);
        inputs.motion_event(10, [0.4, 0.0, 0.0, 0.0]);
        inputs.clear();
        assert_eq!(inputs.current_axes(), [0.0; 4]);
        assert_eq!(inputs.key_event(10, 96, false), None);
    }

    #[test]
    fn android_graphics_recovery_advances_from_vulkan_to_gl_then_software() {
        assert_eq!(
            fallback_android_backend_after_failure("vulkan"),
            GraphicsBackend::OpenGl
        );
        assert_eq!(
            fallback_android_backend_after_failure("opengl"),
            GraphicsBackend::Software
        );
    }

    #[test]
    fn hardware_keyboard_keys_produce_search_characters() {
        assert_eq!(character_from_keycode(29, 0), Some('a'));
        assert_eq!(character_from_keycode(54, META_SHIFT_ON), Some('Z'));
        assert_eq!(character_from_keycode(29, META_CAPS_LOCK_ON), Some('A'));
        assert_eq!(character_from_keycode(7, 0), Some('0'));
        assert_eq!(character_from_keycode(62, 0), Some(' '));
        assert_eq!(character_from_keycode(69, META_SHIFT_ON), Some('_'));
        // Back, Enter and D-pad keys are not text.
        assert_eq!(character_from_keycode(4, 0), None);
        assert_eq!(character_from_keycode(66, 0), None);
        assert_eq!(character_from_keycode(19, 0), None);
    }

    #[test]
    fn joystick_source_uses_android_source_class_mask() {
        assert!(is_joystick_source(0x0100_0010));
        assert!(is_joystick_source(0x0200_0010));
        assert!(!is_joystick_source(0x0000_0401));
        assert!(!is_joystick_source(0x0000_1002));
    }

    #[test]
    fn gamepad_keys_are_separated_from_keyboard_and_pointer_sources() {
        assert!(is_gamepad_key_source(INPUT_SOURCE_GAMEPAD));
        assert!(is_gamepad_key_source(INPUT_SOURCE_DPAD));
        assert!(is_gamepad_key_source(0x0100_0401));
        assert!(is_gamepad_key_source(0x0200_0201));
        assert!(!is_gamepad_key_source(0x0000_0101));
        assert!(!is_gamepad_key_source(0x0000_1002));
    }

    #[test]
    fn android_device_sources_classify_gamepads_and_joysticks() {
        assert!(is_gamepad_device_sources(INPUT_SOURCE_GAMEPAD as i32));
        assert!(is_gamepad_device_sources(INPUT_SOURCE_DPAD as i32));
        assert!(is_gamepad_device_sources(0x0100_0010));
        assert!(!is_gamepad_device_sources(0x0000_0101));
        assert!(!is_gamepad_device_sources(0x0000_1002));
    }

    #[test]
    fn disconnect_detection_only_triggers_when_a_previous_gamepad_disappears() {
        assert!(!removed_gamepad_device(&[], &[]));
        assert!(!removed_gamepad_device(&[4], &[4, 8]));
        assert!(removed_gamepad_device(&[4], &[]));
        assert!(removed_gamepad_device(&[4, 8], &[8]));
    }

    #[test]
    fn reconnect_with_new_android_id_restores_model_and_game_profiles() {
        let settings_directory =
            std::env::temp_dir().join(format!("aceris-gamepad-reconnect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&settings_directory);
        std::fs::create_dir_all(&settings_directory).unwrap();

        let model = gamepad_model_uuid(0x045e, 0x028e).unwrap();
        let identity = aceris_core::GameIdentity::from_title_id(0x0004_0000_1234_5600).unwrap();
        let mut model_mapping = GamepadMapping::default();
        model_mapping.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::X),
        );
        model_mapping
            .save_for_device(&settings_directory, model)
            .unwrap();

        let mut game_mapping = GamepadMapping::default();
        game_mapping.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::Y),
        );
        game_mapping
            .save_for_game(&settings_directory, identity)
            .unwrap();

        let mut model_axes = GamepadAxisSettings::default();
        model_axes.set_invert_x(true);
        model_axes
            .save_for_device(&settings_directory, model)
            .unwrap();

        let mut game_axes = GamepadAxisSettings::default();
        game_axes.set_invert_y(true);
        game_axes
            .save_for_game(&settings_directory, identity)
            .unwrap();

        let mut inputs = AndroidGamepadInputs::default();
        let first_id = 10;
        inputs.set_device_model(
            first_id,
            Some(model),
            GamepadMapping::load_for_context(&settings_directory, Some(model), Some(identity)),
            GamepadAxisSettings::load_for_context(&settings_directory, Some(model), Some(identity)),
        );
        assert_eq!(
            inputs
                .device_mapping(first_id)
                .unwrap()
                .target(aceris_core::input_mapping::GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::Y)
        );
        assert!(inputs.device_axis_settings(first_id).unwrap().invert_y());

        inputs.remove_device(first_id);
        let reconnected_id = 27;
        inputs.set_device_model(
            reconnected_id,
            Some(model),
            GamepadMapping::load_for_context(&settings_directory, Some(model), Some(identity)),
            GamepadAxisSettings::load_for_context(&settings_directory, Some(model), Some(identity)),
        );

        assert_eq!(
            inputs
                .device_mapping(reconnected_id)
                .unwrap()
                .target(aceris_core::input_mapping::GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::Y)
        );
        assert!(
            inputs
                .device_axis_settings(reconnected_id)
                .unwrap()
                .invert_y()
        );
        assert_eq!(inputs.device_mapping(first_id), None);
        assert_eq!(inputs.device_axis_settings(first_id), None);

        let _ = std::fs::remove_dir_all(settings_directory);
    }

    #[test]
    fn changing_game_reloads_profiles_for_all_connected_controllers() {
        let settings_directory =
            std::env::temp_dir().join(format!("aceris-gamepad-game-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&settings_directory);
        std::fs::create_dir_all(&settings_directory).unwrap();

        let first_model = gamepad_model_uuid(0x045e, 0x028e).unwrap();
        let second_model = gamepad_model_uuid(0x046d, 0xc216).unwrap();
        let first_game = aceris_core::GameIdentity::from_title_id(0x0004_0000_1111_0000).unwrap();
        let second_game = aceris_core::GameIdentity::from_title_id(0x0004_0000_2222_0000).unwrap();

        let mut first_game_mapping = GamepadMapping::default();
        first_game_mapping.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::B),
        );
        first_game_mapping
            .save_for_game(&settings_directory, first_game)
            .unwrap();
        let mut second_game_mapping = GamepadMapping::default();
        second_game_mapping.set_target(
            aceris_core::input_mapping::GamepadControl::South,
            Some(aceris_core::input_mapping::PadButton::Y),
        );
        second_game_mapping
            .save_for_game(&settings_directory, second_game)
            .unwrap();

        let mut first_model_axes = GamepadAxisSettings::default();
        first_model_axes.set_invert_x(true);
        first_model_axes
            .save_for_device(&settings_directory, first_model)
            .unwrap();
        let mut second_model_axes = GamepadAxisSettings::default();
        second_model_axes.set_invert_y(true);
        second_model_axes
            .save_for_device(&settings_directory, second_model)
            .unwrap();

        let mut inputs = AndroidGamepadInputs::default();
        inputs.set_device_model(
            10,
            Some(first_model),
            GamepadMapping::load_for_context(
                &settings_directory,
                Some(first_model),
                Some(first_game),
            ),
            GamepadAxisSettings::load_for_context(
                &settings_directory,
                Some(first_model),
                Some(first_game),
            ),
        );
        inputs.set_device_model(
            11,
            Some(second_model),
            GamepadMapping::load_for_context(
                &settings_directory,
                Some(second_model),
                Some(first_game),
            ),
            GamepadAxisSettings::load_for_context(
                &settings_directory,
                Some(second_model),
                Some(first_game),
            ),
        );
        assert_eq!(
            inputs
                .device_mapping(10)
                .unwrap()
                .target(aceris_core::input_mapping::GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::B)
        );
        assert_eq!(
            inputs
                .device_mapping(11)
                .unwrap()
                .target(aceris_core::input_mapping::GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::A)
        );

        reload_gamepad_profiles_for_identity(
            &settings_directory,
            &mut inputs,
            &[10, 11],
            Some(second_game),
        );

        assert_eq!(
            inputs
                .device_mapping(10)
                .unwrap()
                .target(aceris_core::input_mapping::GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::A)
        );
        assert_eq!(
            inputs
                .device_mapping(11)
                .unwrap()
                .target(aceris_core::input_mapping::GamepadControl::South),
            Some(aceris_core::input_mapping::PadButton::Y)
        );
        assert_eq!(inputs.device_axis_settings(10), Some(first_model_axes));
        assert_eq!(inputs.device_axis_settings(11), Some(second_model_axes));

        let _ = std::fs::remove_dir_all(settings_directory);
    }

    #[test]
    fn reconnect_detection_reports_only_new_gamepad_ids() {
        assert!(added_gamepad_devices(&[], &[]).is_empty());
        assert_eq!(added_gamepad_devices(&[4], &[4, 8]), vec![8]);
        assert_eq!(added_gamepad_devices(&[4, 8], &[8, 12]), vec![12]);
        assert!(added_gamepad_devices(&[4, 8], &[4, 8]).is_empty());
    }
}
