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
        com_release, delete_media_type, AM_MEDIA_TYPE, AMPROPSETID_PIN, AUDIO_FRIENDLY_NAME,
        AUDIO_FRIENDLY_NAME_P2, AUDIO_FRIENDLY_NAME_P3, CLASS_E_CLASSNOTAVAILABLE,
        CLSID_LANSTREAM_AUDIO, CLSID_LANSTREAM_AUDIO_P2, CLSID_LANSTREAM_AUDIO_P3,
        CLSID_LANSTREAM_VIDEO, CLSID_LANSTREAM_VIDEO_P2, CLSID_LANSTREAM_VIDEO_P3, E_NOINTERFACE,
        GUID_NULL, IAMVideoProcAmpVtbl, IBaseFilterVtbl, IClassFactoryVtbl, IID_IBASE_FILTER,
        IID_ICLASS_FACTORY, IID_IAM_FILTER_MISC_FLAGS, IID_IAM_STREAM_CONFIG, IID_IAM_VIDEO_PROC_AMP,
        IID_IKS_PROPERTY_SET, IID_IPIN, IKsPropertySetVtbl, IPinVtbl, LANSTREAM_SLOTS,
        PIN_CATEGORY_CAPTURE, VIDEO_FRIENDLY_NAME, VIDEO_FRIENDLY_NAME_P2, VIDEO_FRIENDLY_NAME_P3,
    };
    use std::ptr::null_mut;

    fn wide_to_string(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len])
    }

    #[test]
    fn legacy_capture_card_names_and_clsids_are_unchanged() {
        // These exact values are relied on by the installer and `check_vcam_registered`.
        assert_eq!(VIDEO_FRIENDLY_NAME, "LANStream Capture Card");
        assert_eq!(AUDIO_FRIENDLY_NAME, "LANStream Capture Card");
        assert_eq!(CLSID_LANSTREAM_VIDEO, LANSTREAM_SLOTS[0].video_clsid);
        assert_eq!(CLSID_LANSTREAM_AUDIO, LANSTREAM_SLOTS[0].audio_clsid);
        assert_eq!(
            LANSTREAM_SLOTS[0].video_clsid_str,
            "{B842F6E1-9D31-4E5C-A7F0-19C8E3405001}"
        );
        assert_eq!(
            LANSTREAM_SLOTS[0].audio_clsid_str,
            "{B842F6E1-9D31-4E5C-A7F0-19C8E3405002}"
        );

        // Three profiles: P1 legacy + P2/P3 with distinct CLSIDs and names.
        assert_eq!(LANSTREAM_SLOTS.len(), 3);
        assert_eq!(LANSTREAM_SLOTS[1].slot, 2);
        assert_eq!(LANSTREAM_SLOTS[2].slot, 3);
        assert_eq!(VIDEO_FRIENDLY_NAME_P2, "LANStream Capture P2");
        assert_eq!(AUDIO_FRIENDLY_NAME_P2, "LANStream Capture P2");
        assert_eq!(VIDEO_FRIENDLY_NAME_P3, "LANStream Capture P3");
        assert_eq!(AUDIO_FRIENDLY_NAME_P3, "LANStream Capture P3");
        assert_eq!(CLSID_LANSTREAM_VIDEO_P2, LANSTREAM_SLOTS[1].video_clsid);
        assert_eq!(CLSID_LANSTREAM_AUDIO_P2, LANSTREAM_SLOTS[1].audio_clsid);
        assert_eq!(CLSID_LANSTREAM_VIDEO_P3, LANSTREAM_SLOTS[2].video_clsid);
        assert_eq!(CLSID_LANSTREAM_AUDIO_P3, LANSTREAM_SLOTS[2].audio_clsid);
        assert_eq!(
            LANSTREAM_SLOTS[1].video_clsid_str,
            "{B842F6E1-9D31-4E5C-A7F0-19C8E3405003}"
        );
        assert_eq!(
            LANSTREAM_SLOTS[1].audio_clsid_str,
            "{B842F6E1-9D31-4E5C-A7F0-19C8E3405004}"
        );
        assert_eq!(
            LANSTREAM_SLOTS[2].video_clsid_str,
            "{B842F6E1-9D31-4E5C-A7F0-19C8E3405005}"
        );
        assert_eq!(
            LANSTREAM_SLOTS[2].audio_clsid_str,
            "{B842F6E1-9D31-4E5C-A7F0-19C8E3405006}"
        );

        // P2/P3 names must not contain the legacy P1 name: tiktokTP resolves a
        // saved camera by exact id/name and then by substring, so a containment
        // would risk silently opening the P1 camera for a P2/P3 profile.
        for info in [LANSTREAM_SLOTS[1], LANSTREAM_SLOTS[2]] {
            for legacy in [VIDEO_FRIENDLY_NAME, AUDIO_FRIENDLY_NAME] {
                assert!(!info.video_friendly_name.contains(legacy));
                assert!(!info.audio_friendly_name.contains(legacy));
            }
            assert_eq!(info.video_friendly_name, info.audio_friendly_name);
        }

        // Every slot exposes a unique (video, audio) CLSID pair.
        let mut all = Vec::new();
        for info in LANSTREAM_SLOTS.iter() {
            all.push(info.video_clsid);
            all.push(info.audio_clsid);
        }
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert_ne!(all[i], all[j], "CLSID {i} and {j} must differ");
            }
        }
    }

    #[test]
    fn class_factory_maps_every_slot_clsid_to_the_matching_filter() {
        let _guard = com_server::COM_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());

        // Unknown CLSIDs are rejected instead of silently creating a filter.
        let unknown = dshow::GUID {
            data1: 0xDEAD_BEEF,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        };
        let mut unknown_cf: *mut c_void = null_mut();
        assert_eq!(
            DllGetClassObject(&unknown, &IID_ICLASS_FACTORY, &mut unknown_cf),
            CLASS_E_CLASSNOTAVAILABLE
        );
        assert!(unknown_cf.is_null());

        for info in LANSTREAM_SLOTS.iter() {
            for (clsid, is_audio) in [(info.video_clsid, false), (info.audio_clsid, true)] {
                let mut cf_ptr: *mut c_void = null_mut();
                let hr = DllGetClassObject(&clsid, &IID_ICLASS_FACTORY, &mut cf_ptr);
                assert_eq!(hr, S_OK, "slot {} audio={is_audio} must be creatable", info.slot);
                assert!(!cf_ptr.is_null());

                let cf_vt = unsafe { &**(cf_ptr as *const *const IClassFactoryVtbl) };
                let mut bf_ptr: *mut c_void = null_mut();
                let hr2 =
                    unsafe { (cf_vt.CreateInstance)(cf_ptr, null_mut(), &IID_IBASE_FILTER, &mut bf_ptr) };
                assert_eq!(hr2, S_OK);
                assert!(!bf_ptr.is_null());
                unsafe { com_release(cf_ptr) };

                let bf_vt = unsafe { &**(bf_ptr as *const *const IBaseFilterVtbl) };

                // Each filter reports the exact CLSID its class factory was requested with.
                let mut got_clsid = GUID_NULL;
                assert_eq!(unsafe { (bf_vt.GetClassID)(bf_ptr, &mut got_clsid) }, S_OK);
                assert_eq!(got_clsid, clsid, "slot {} is_audio={is_audio}", info.slot);

                let mut misc_ptr: *mut c_void = null_mut();
                assert_eq!(
                    unsafe { (bf_vt.QueryInterface)(bf_ptr, &IID_IAM_FILTER_MISC_FLAGS, &mut misc_ptr) },
                    S_OK
                );
                unsafe { com_release(misc_ptr) };

                let mut proc_ptr: *mut c_void = null_mut();
                let proc_hr =
                    unsafe { (bf_vt.QueryInterface)(bf_ptr, &IID_IAM_VIDEO_PROC_AMP, &mut proc_ptr) };
                if is_audio {
                    // The audio-only filter never exposes the video proc-amp interface.
                    assert_eq!(proc_hr, E_NOINTERFACE);
                    assert!(proc_ptr.is_null());
                } else {
                    assert_eq!(proc_hr, S_OK);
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

                // Pin layout stays as before for every slot: composite video filter = 2 pins
                // (Video, Audio), audio-only filter = 1 pin (Audio); pin names are constant.
                let mut enum_ptr: *mut c_void = null_mut();
                assert_eq!(unsafe { (bf_vt.EnumPins)(bf_ptr, &mut enum_ptr) }, S_OK);
                let e_vt = unsafe { &**(enum_ptr as *const *const dshow::IEnumPinsVtbl) };
                let expected_names: &[&str] = if is_audio {
                    &["Capture Audio"]
                } else {
                    &["Capture", "Capture Audio"]
                };
                let mut pins = [null_mut(); 2];
                let mut fetched = 0u32;
                let next_hr = unsafe { (e_vt.Next)(enum_ptr, 2, pins.as_mut_ptr(), &mut fetched) };
                if expected_names.len() == 2 {
                    assert_eq!(next_hr, S_OK);
                } else {
                    assert_eq!(next_hr, S_FALSE);
                }
                assert_eq!(fetched as usize, expected_names.len(), "slot {} is_audio={is_audio}", info.slot);
                for (i, expected) in expected_names.iter().enumerate() {
                    let p_vt = unsafe { &**(pins[i] as *const *const IPinVtbl) };
                    let mut pin_info: dshow::PIN_INFO = unsafe { std::mem::zeroed() };
                    assert_eq!(unsafe { (p_vt.QueryPinInfo)(pins[i], &mut pin_info) }, S_OK);
                    assert_eq!(wide_to_string(&pin_info.achName), *expected);
                    assert!(!pin_info.pFilter.is_null());
                    unsafe { com_release(pin_info.pFilter) };
                }
                let mut extra: *mut c_void = null_mut();
                let mut extra_fetched = 0u32;
                assert_eq!(unsafe { (e_vt.Next)(enum_ptr, 1, &mut extra, &mut extra_fetched) }, S_FALSE);
                assert_eq!(extra_fetched, 0);
                unsafe { com_release(enum_ptr) };

                // Pin 0 of every filter exposes IAMStreamConfig and reports the capture category.
                let p_vt = unsafe { &**(pins[0] as *const *const IPinVtbl) };
                let mut sc_ptr: *mut c_void = null_mut();
                assert_eq!(
                    unsafe { (p_vt.QueryInterface)(pins[0], &IID_IAM_STREAM_CONFIG, &mut sc_ptr) },
                    S_OK
                );
                let sc_vt = unsafe { &**(sc_ptr as *const *const dshow::IAMStreamConfigVtbl) };
                let mut mt: *mut AM_MEDIA_TYPE = null_mut();
                assert_eq!(unsafe { (sc_vt.GetFormat)(sc_ptr, &mut mt) }, S_OK);
                assert!(!mt.is_null());
                unsafe {
                    delete_media_type(mt);
                    com_release(sc_ptr);
                }

                let mut ks_ptr: *mut c_void = null_mut();
                assert_eq!(
                    unsafe { (p_vt.QueryInterface)(pins[0], &IID_IKS_PROPERTY_SET, &mut ks_ptr) },
                    S_OK
                );
                let ks_vt = unsafe { &**(ks_ptr as *const *const IKsPropertySetVtbl) };
                let mut cat = GUID_NULL;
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
                    // IID_IPIN identity roundtrip.
                    let mut ipin_again: *mut c_void = null_mut();
                    assert_eq!((p_vt.QueryInterface)(pins[0], &IID_IPIN, &mut ipin_again), S_OK);
                    com_release(ipin_again);
                    for pin in pins.into_iter().take(expected_names.len()) {
                        com_release(pin);
                    }
                    com_release(bf_ptr);
                }
            }
        }
        assert_eq!(DllCanUnloadNow(), S_OK);
    }
}
