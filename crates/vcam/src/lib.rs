#![allow(non_snake_case, non_camel_case_types)]

mod com_server;
mod convert;
mod dshow;

use com_server::{
    active_lock_count, com_get_class_object, register_filters_in_registry,
    unregister_filters_in_registry, DLL_HINSTANCE,
};
use dshow::{GUID, S_FALSE, S_OK};
use std::ffi::c_void;
use std::sync::atomic::Ordering;

#[link(name = "kernel32")]
extern "system" {
    fn DisableThreadLibraryCalls(hLibModule: *mut c_void) -> i32;
}

#[no_mangle]
pub extern "system" fn DllMain(hinst: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == 1 {
        DLL_HINSTANCE.store(hinst as usize, Ordering::Release);
        unsafe {
            DisableThreadLibraryCalls(hinst);
        }
    }
    1
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> i32 {
    if active_lock_count() == 0 {
        S_OK
    } else {
        S_FALSE
    }
}

#[no_mangle]
pub extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    unsafe { com_get_class_object(rclsid, riid, ppv) }
}

#[no_mangle]
pub extern "system" fn DllRegisterServer() -> i32 {
    unsafe { register_filters_in_registry() }
}

#[no_mangle]
pub extern "system" fn DllUnregisterServer() -> i32 {
    unsafe { unregister_filters_in_registry() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dshow::{
        com_release, delete_media_type, AM_MEDIA_TYPE, CLSID_LANSTREAM_AUDIO,
        CLSID_LANSTREAM_VIDEO, IAMVideoProcAmpVtbl, IBaseFilterVtbl, IClassFactoryVtbl,
        IID_IBASE_FILTER, IID_ICLASS_FACTORY, IID_IAM_FILTER_MISC_FLAGS, IID_IAM_STREAM_CONFIG,
        IID_IAM_VIDEO_PROC_AMP, IID_IKS_PROPERTY_SET, IID_IPIN, IKsPropertySetVtbl, IPinVtbl,
        PIN_CATEGORY_CAPTURE, AMPROPSETID_PIN, AUDIO_FRIENDLY_NAME, VIDEO_FRIENDLY_NAME,
    };
    use std::ptr::null_mut;

    #[test]
    fn com_class_factory_creates_video_and_audio_filters_and_enumerates_pins() {
        let _guard = com_server::COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(VIDEO_FRIENDLY_NAME, AUDIO_FRIENDLY_NAME);
        assert_eq!(VIDEO_FRIENDLY_NAME, "LANStream Capture Card");

        for clsid in [CLSID_LANSTREAM_VIDEO, CLSID_LANSTREAM_AUDIO] {
            let mut cf_ptr: *mut c_void = null_mut();
            let hr = DllGetClassObject(&clsid, &IID_ICLASS_FACTORY, &mut cf_ptr);
            assert_eq!(hr, S_OK);
            assert!(!cf_ptr.is_null());

            let cf_vt = unsafe { &**(cf_ptr as *const *const IClassFactoryVtbl) };
            let mut bf_ptr: *mut c_void = null_mut();
            let hr2 = unsafe { (cf_vt.CreateInstance)(cf_ptr, null_mut(), &IID_IBASE_FILTER, &mut bf_ptr) };
            assert_eq!(hr2, S_OK);
            assert!(!bf_ptr.is_null());
            unsafe { com_release(cf_ptr) };

            let bf_vt = unsafe { &**(bf_ptr as *const *const IBaseFilterVtbl) };
            let mut misc_ptr: *mut c_void = null_mut();
            assert_eq!(unsafe { (bf_vt.QueryInterface)(bf_ptr, &IID_IAM_FILTER_MISC_FLAGS, &mut misc_ptr) }, S_OK);
            unsafe { com_release(misc_ptr) };

            if clsid == CLSID_LANSTREAM_VIDEO {
                let mut proc_ptr: *mut c_void = null_mut();
                assert_eq!(
                    unsafe { (bf_vt.QueryInterface)(bf_ptr, &IID_IAM_VIDEO_PROC_AMP, &mut proc_ptr) },
                    S_OK
                );
                let proc_vt = unsafe { &**(proc_ptr as *const *const IAMVideoProcAmpVtbl) };
                let (mut mn, mut mx, mut st, mut df, mut cf) = (0, 0, 0, 0, 0);
                assert_eq!(
                    unsafe { (proc_vt.GetRange)(proc_ptr, 10, &mut mn, &mut mx, &mut st, &mut df, &mut cf) },
                    S_OK
                );
                assert_eq!(unsafe { (proc_vt.Set)(proc_ptr, 10, 1, 2) }, S_OK);
                let (mut gv, mut gfl) = (0, 0);
                assert_eq!(unsafe { (proc_vt.Get)(proc_ptr, 10, &mut gv, &mut gfl) }, S_OK);
                assert_eq!((gv, gfl), (1, 2));
                unsafe { com_release(proc_ptr) };
            }

            let mut enum_ptr: *mut c_void = null_mut();
            assert_eq!(unsafe { (bf_vt.EnumPins)(bf_ptr, &mut enum_ptr) }, S_OK);
            let e_vt = unsafe { &**(enum_ptr as *const *const dshow::IEnumPinsVtbl) };
            let mut pin_ptr: *mut c_void = null_mut();
            let mut fetched = 0u32;
            assert_eq!(unsafe { (e_vt.Next)(enum_ptr, 1, &mut pin_ptr, &mut fetched) }, S_OK);
            assert_eq!(fetched, 1);
            unsafe { com_release(enum_ptr) };

            // Query IAMStreamConfig + IKsPropertySet category on Pin
            let p_vt = unsafe { &**(pin_ptr as *const *const IPinVtbl) };
            let mut sc_ptr: *mut c_void = null_mut();
            assert_eq!(unsafe { (p_vt.QueryInterface)(pin_ptr, &IID_IAM_STREAM_CONFIG, &mut sc_ptr) }, S_OK);
            let sc_vt = unsafe { &**(sc_ptr as *const *const dshow::IAMStreamConfigVtbl) };
            let mut mt: *mut AM_MEDIA_TYPE = null_mut();
            assert_eq!(unsafe { (sc_vt.GetFormat)(sc_ptr, &mut mt) }, S_OK);
            assert!(!mt.is_null());
            unsafe {
                delete_media_type(mt);
                com_release(sc_ptr);
            }

            let mut ks_ptr: *mut c_void = null_mut();
            assert_eq!(unsafe { (p_vt.QueryInterface)(pin_ptr, &IID_IKS_PROPERTY_SET, &mut ks_ptr) }, S_OK);
            let ks_vt = unsafe { &**(ks_ptr as *const *const IKsPropertySetVtbl) };
            let mut cat = dshow::GUID_NULL;
            let mut ret_b = 0u32;
            assert_eq!(
                unsafe {
                    (ks_vt.Get)(
                        ks_ptr,
                        &AMPROPSETID_PIN,
                        0,
                        null_mut(),
                        0,
                        &mut cat as *mut _ as *mut c_void,
                        std::mem::size_of::<dshow::GUID>() as u32,
                        &mut ret_b,
                    )
                },
                S_OK
            );
            assert_eq!(cat, PIN_CATEGORY_CAPTURE);
            unsafe {
                com_release(ks_ptr);
                // Test QueryPinInfo AddRef contract before Releasing pin & filter
                let mut info: dshow::PIN_INFO = std::mem::zeroed();
                assert_eq!((p_vt.QueryPinInfo)(pin_ptr, &mut info), S_OK);
                assert!(!info.pFilter.is_null());
                com_release(info.pFilter);

                // Query IID_IPIN identity roundtrip
                let mut ipin_again: *mut c_void = null_mut();
                assert_eq!((p_vt.QueryInterface)(pin_ptr, &IID_IPIN, &mut ipin_again), S_OK);
                com_release(ipin_again);

                com_release(pin_ptr);
                com_release(bf_ptr);
            }
        }
        assert_eq!(DllCanUnloadNow(), S_OK);
    }
}
