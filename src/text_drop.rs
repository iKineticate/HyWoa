//! Native Windows text drag-and-drop for the translation window.
//!
//! Slint's winit backend does not forward external drops to the UI, and winit's
//! own drop target only accepts file lists (CF_HDROP).  This module replaces
//! that per-window target with one that accepts plain text (CF_UNICODETEXT,
//! with a CF_TEXT fallback) and forwards it into the existing UI event channel.
//!
//! Windows UIPI blocks OLE drops from a lower-integrity process into an
//! elevated one.  The normal Release runs asInvoker so ordinary applications
//! can drop text here; when the user starts it as administrator, only elevated
//! sources can drop text.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use windows::core::{implement, Ref};
use windows::Win32::Foundation::{HGLOBAL, HWND, POINTL};
use windows::Win32::Globalization::{
    MultiByteToWideChar, CP_ACP, MULTI_BYTE_TO_WIDE_CHAR_FLAGS,
};
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, STGMEDIUM, TYMED_HGLOBAL};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop,
    ReleaseStgMedium, RevokeDragDrop, CF_TEXT, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY,
    DROPEFFECT_NONE,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;

use crate::UiEvent;

const COPY_EFFECT: u32 = DROPEFFECT_COPY.0;
const NONE_EFFECT: u32 = DROPEFFECT_NONE.0;

fn text_format(cf_format: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: cf_format,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

/// Owns the STGMEDIUM so every exit path releases it exactly once.
struct StgMediumGuard(STGMEDIUM);

impl Drop for StgMediumGuard {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

/// Releases a global-memory lock on drop.
struct GlobalLockGuard(HGLOBAL);

impl Drop for GlobalLockGuard {
    fn drop(&mut self) {
        // GlobalUnlock returns FALSE when the last lock is released, which the
        // windows wrapper reports as Err. That is not an error here.
        let _ = unsafe { GlobalUnlock(self.0) };
    }
}

fn with_hglobal_bytes<R>(
    data: &IDataObject,
    format: FORMATETC,
    f: impl FnOnce(&[u8]) -> Option<R>,
) -> Option<R> {
    let medium = unsafe { data.GetData(&format) }.ok()?;
    let medium = StgMediumGuard(medium);
    if medium.0.tymed != TYMED_HGLOBAL.0 as u32 {
        return None;
    }
    let hglobal = unsafe { medium.0.u.hGlobal };
    if hglobal.0.is_null() {
        return None;
    }
    let size = unsafe { GlobalSize(hglobal) };
    if size == 0 {
        return None;
    }
    let ptr = unsafe { GlobalLock(hglobal) };
    if ptr.is_null() {
        return None;
    }
    let _lock = GlobalLockGuard(hglobal);
    let bytes = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), size) };
    f(bytes)
}

fn read_unicode_text(data: &IDataObject) -> Option<String> {
    with_hglobal_bytes(data, text_format(CF_UNICODETEXT.0), |bytes| {
        if bytes.len() < 2 {
            return None;
        }
        let mut units = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.chunks_exact(2) {
            let unit = u16::from_ne_bytes([pair[0], pair[1]]);
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        Some(String::from_utf16_lossy(&units))
    })
}

fn read_ansi_text(data: &IDataObject) -> Option<String> {
    with_hglobal_bytes(data, text_format(CF_TEXT.0), |bytes| {
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        let bytes = &bytes[..len];
        if bytes.is_empty() {
            return Some(String::new());
        }
        let flags = MULTI_BYTE_TO_WIDE_CHAR_FLAGS(0);
        unsafe {
            let needed = MultiByteToWideChar(CP_ACP, flags, bytes, None);
            if needed <= 0 {
                return None;
            }
            let mut wide = vec![0u16; needed as usize];
            let got = MultiByteToWideChar(CP_ACP, flags, bytes, Some(&mut wide));
            if got <= 0 {
                return None;
            }
            wide.truncate(got as usize);
            Some(String::from_utf16_lossy(&wide))
        }
    })
}

fn read_text(data: &IDataObject) -> Option<String> {
    read_unicode_text(data).or_else(|| read_ansi_text(data))
}

#[implement(IDropTarget)]
struct TextDropTarget {
    tx: mpsc::Sender<UiEvent>,
    effect: AtomicU32,
}

fn write_effect(pdweffect: *mut DROPEFFECT, effect: DROPEFFECT) {
    if !pdweffect.is_null() {
        unsafe { *pdweffect = effect };
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for TextDropTarget_Impl {
    fn DragEnter(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let can_copy = pdataobj
            .as_ref()
            .is_some_and(|data| read_text(data).is_some());
        let effect = if can_copy {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        crate::log_line(&format!("text drop: DragEnter can_copy={can_copy}"));
        self.effect.store(effect.0, Ordering::Relaxed);
        write_effect(pdweffect, effect);
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let effect = if self.effect.load(Ordering::Relaxed) == COPY_EFFECT {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        write_effect(pdweffect, effect);
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.effect.store(NONE_EFFECT, Ordering::Relaxed);
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Ref<'_, IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        _pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        if let Some(text) = pdataobj.as_ref().and_then(read_text) {
            crate::log_line(&format!(
                "text drop: Drop chars={}",
                text.chars().count()
            ));
            let _ = self.tx.send(UiEvent::DroppedText(text));
            self.effect.store(COPY_EFFECT, Ordering::Relaxed);
            write_effect(pdweffect, DROPEFFECT_COPY);
        } else {
            crate::log_line("text drop: Drop had no text");
            self.effect.store(NONE_EFFECT, Ordering::Relaxed);
            write_effect(pdweffect, DROPEFFECT_NONE);
        }
        Ok(())
    }
}

/// Keeps the registered OLE drop target and COM initialization alive.
pub(crate) struct TextDropRegistration {
    hwnd: HWND,
    target: Option<IDropTarget>,
}

impl Drop for TextDropRegistration {
    fn drop(&mut self) {
        unsafe { let _ = RevokeDragDrop(self.hwnd); }
        // Release our target reference before balancing OleInitialize.
        self.target = None;
        unsafe { OleUninitialize() }
    }
}

pub(crate) fn register(
    hwnd: HWND,
    tx: mpsc::Sender<UiEvent>,
) -> Result<TextDropRegistration, String> {
    if hwnd.0.is_null() {
        return Err("窗口句柄为空".into());
    }
    unsafe {
        OleInitialize(None).map_err(|e| format!("OleInitialize 失败：{e}"))?;

        let target: IDropTarget = TextDropTarget {
            tx,
            effect: AtomicU32::new(NONE_EFFECT),
        }
        .into();

        // winit registers a CF_HDROP-only target during window creation. Slint
        // does not expose those dropped-file events, so replace it for this
        // window and accept plain text instead.
        let _ = RevokeDragDrop(hwnd);
        if let Err(e) = RegisterDragDrop(hwnd, &target) {
            drop(target);
            OleUninitialize();
            return Err(format!("RegisterDragDrop 失败：{e}"));
        }

        Ok(TextDropRegistration {
            hwnd,
            target: Some(target),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::ManuallyDrop;

    use windows::core::{implement, Ref};
    use windows::Win32::Foundation::{
        GlobalFree, DV_E_FORMATETC, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, S_OK,
    };
    use windows::Win32::System::Com::{
        IAdviseSink, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA, STGMEDIUM_0,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GMEM_MOVEABLE};

    #[implement(IDataObject)]
    struct FakeDataObject {
        bytes: Vec<u8>,
        format: u16,
    }

    #[allow(non_snake_case)]
    impl IDataObject_Impl for FakeDataObject_Impl {
        fn GetData(&self, pformatetcin: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
            if pformatetcin.is_null() {
                return Err(E_POINTER.into());
            }
            let format = unsafe { *pformatetcin };
            if format.cfFormat != self.format {
                return Err(DV_E_FORMATETC.into());
            }
            let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, self.bytes.len())? };
            let ptr = unsafe { GlobalLock(hglobal) };
            if ptr.is_null() {
                unsafe { let _ = GlobalFree(Some(hglobal)); }
                return Err(E_OUTOFMEMORY.into());
            }
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.bytes.as_ptr(),
                    ptr.cast::<u8>(),
                    self.bytes.len(),
                );
                let _ = GlobalUnlock(hglobal);
            }
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: hglobal },
                pUnkForRelease: ManuallyDrop::new(None),
            })
        }

        fn GetDataHere(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *mut STGMEDIUM,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn QueryGetData(&self, pformatetc: *const FORMATETC) -> windows::core::HRESULT {
            if pformatetc.is_null() {
                return E_POINTER;
            }
            let format = unsafe { *pformatetc };
            if format.cfFormat == self.format {
                S_OK
            } else {
                DV_E_FORMATETC
            }
        }

        fn GetCanonicalFormatEtc(
            &self,
            _pformatectin: *const FORMATETC,
            _pformatectout: *mut FORMATETC,
        ) -> windows::core::HRESULT {
            E_NOTIMPL
        }

        fn SetData(
            &self,
            _pformatetc: *const FORMATETC,
            _pmedium: *const STGMEDIUM,
            _frelease: windows::core::BOOL,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn EnumFormatEtc(&self, _dwdirection: u32) -> windows::core::Result<IEnumFORMATETC> {
            Err(E_NOTIMPL.into())
        }

        fn DAdvise(
            &self,
            _pformatetc: *const FORMATETC,
            _advf: u32,
            _padvsink: Ref<'_, IAdviseSink>,
        ) -> windows::core::Result<u32> {
            Err(E_NOTIMPL.into())
        }

        fn DUnadvise(&self, _dwconnection: u32) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
            Err(E_NOTIMPL.into())
        }
    }

    fn utf16_bytes(text: &str) -> Vec<u8> {
        text.encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(|unit| unit.to_ne_bytes())
            .collect()
    }

    fn ansi_bytes(text: &str) -> Vec<u8> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        bytes
    }

    fn make_data(bytes: Vec<u8>, format: u16) -> IDataObject {
        FakeDataObject { bytes, format }.into()
    }

    fn drop_effect(target: &IDropTarget, data: &IDataObject) -> DROPEFFECT {
        let mut effect = DROPEFFECT_NONE;
        unsafe {
            target
                .DragEnter(
                    data,
                    MODIFIERKEYS_FLAGS(0),
                    POINTL { x: 0, y: 0 },
                    &mut effect,
                )
                .unwrap();
            assert_eq!(effect.0, DROPEFFECT_COPY.0);
            target
                .Drop(
                    data,
                    MODIFIERKEYS_FLAGS(0),
                    POINTL { x: 0, y: 0 },
                    &mut effect,
                )
                .unwrap();
        }
        effect
    }

    #[test]
    fn drop_unicode_text_sends_ui_event() {
        let (tx, rx) = mpsc::channel();
        let target: IDropTarget = TextDropTarget {
            tx,
            effect: AtomicU32::new(NONE_EFFECT),
        }
        .into();
        let data = make_data(utf16_bytes("拖入文本 drop"), CF_UNICODETEXT.0);
        assert_eq!(
            drop_effect(&target, &data).0,
            DROPEFFECT_COPY.0
        );
        match rx.try_recv().unwrap() {
            UiEvent::DroppedText(text) => assert_eq!(text, "拖入文本 drop"),
            _ => panic!("unexpected UI event"),
        }
    }

    #[test]
    fn drop_ansi_text_falls_back_when_unicode_is_missing() {
        let (tx, rx) = mpsc::channel();
        let target: IDropTarget = TextDropTarget {
            tx,
            effect: AtomicU32::new(NONE_EFFECT),
        }
        .into();
        let data = make_data(ansi_bytes("ANSI fallback"), CF_TEXT.0);
        assert_eq!(
            drop_effect(&target, &data).0,
            DROPEFFECT_COPY.0
        );
        match rx.try_recv().unwrap() {
            UiEvent::DroppedText(text) => assert_eq!(text, "ANSI fallback"),
            _ => panic!("unexpected UI event"),
        }
    }

    #[test]
    fn non_text_payload_is_rejected() {
        let (tx, rx) = mpsc::channel();
        let target: IDropTarget = TextDropTarget {
            tx,
            effect: AtomicU32::new(NONE_EFFECT),
        }
        .into();
        let data = make_data(vec![1, 2, 3], 0);
        let mut effect = DROPEFFECT_COPY;
        unsafe {
            target
                .DragEnter(
                    &data,
                    MODIFIERKEYS_FLAGS(0),
                    POINTL { x: 0, y: 0 },
                    &mut effect,
                )
                .unwrap();
        }
        assert_eq!(effect.0, DROPEFFECT_NONE.0);
        let mut effect = DROPEFFECT_COPY;
        unsafe {
            target
                .Drop(
                    &data,
                    MODIFIERKEYS_FLAGS(0),
                    POINTL { x: 0, y: 0 },
                    &mut effect,
                )
                .unwrap();
        }
        assert_eq!(effect.0, DROPEFFECT_NONE.0);
        assert!(rx.try_recv().is_err());
    }
}
