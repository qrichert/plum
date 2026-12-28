//! Veto Windows Shell operations that would bypass the Recycle Bin.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{E_ABORT, S_OK};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOF_ALLOWUNDO, FOF_NOERRORUI, FOF_SILENT, FOFX_EARLYFAILURE, FOFX_RECYCLEONDELETE,
    FileOperation, IFileOperation, IFileOperationProgressSink, IFileOperationProgressSink_Impl,
    IShellItem, SHCreateItemFromParsingName, TSF_DELETE_RECYCLE_IF_POSSIBLE,
};
use windows_core::{ComObject, HRESULT, PCWSTR, Ref, Result, implement};

pub fn move_file(path: &Path) -> io::Result<()> {
    if !super::available() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Recycling is unavailable",
        ));
    }
    recycle(path)
}

fn recycle(path: &Path) -> io::Result<()> {
    let path = crate::external::shell_path(path)?;
    // SAFETY: Use a single-threaded apartment on the library worker.
    // Balance every success, including `S_FALSE`, after dropping all
    // Shell interfaces on this same thread.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .map_err(io::Error::other)?;
    }
    let result = perform(&path);
    unsafe { CoUninitialize() };
    result.map_err(io::Error::other)
}

fn perform(path: &[u16]) -> Result<()> {
    let progress = ComObject::new(RecycleOnly::default());
    let sink = progress.to_interface::<IFileOperationProgressSink>();
    // SAFETY: The Shell path is nul-terminated and lives through the
    // operation. COM is initialized and the sink outlives the call.
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(path.as_ptr()), None)?;
        let operation: IFileOperation =
            CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
        operation.SetOperationFlags(
            FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_SILENT | FOF_NOERRORUI | FOFX_EARLYFAILURE,
        )?;
        operation.DeleteItem(&item, &sink)?;
        let performed = operation.PerformOperations();
        let aborted = operation.GetAnyOperationsAborted()?.as_bool();
        performed?;
        // A successful batch alone does not establish that the item
        // reached the Recycle Bin. Require the per-item result too.
        if aborted || !progress.get().recycled.load(Ordering::Acquire) {
            return Err(E_ABORT.into());
        }
    }
    Ok(())
}

#[implement(IFileOperationProgressSink)]
#[derive(Default)]
struct RecycleOnly {
    recycled: AtomicBool,
}

impl IFileOperationProgressSink_Impl for RecycleOnly_Impl {
    fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> Result<()> {
        // SECURITY: Reject a permanent delete before it happens.
        // Never allow the Shell to retry without recycling.
        if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0.cast_unsigned() == 0 {
            return Err(E_ABORT.into());
        }
        Ok(())
    }

    fn PostDeleteItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        result: HRESULT,
        recycled: Ref<IShellItem>,
    ) -> Result<()> {
        self.recycled
            .store(result == S_OK && !recycled.is_null(), Ordering::Release);
        result.ok()
    }

    // Only one delete is queued. The interface also requires
    // callbacks for other file operations and progress notifications.
    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, result: HRESULT) -> Result<()> {
        result.ok()
    }
    fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Err(E_ABORT.into())
    }
    fn PostRenameItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        Err(E_ABORT.into())
    }
    fn PostMoveItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
    ) -> Result<()> {
        Err(E_ABORT.into())
    }
    fn PostCopyItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
        Err(E_ABORT.into())
    }
    fn PostNewItem(
        &self,
        _: u32,
        _: Ref<IShellItem>,
        _: &PCWSTR,
        _: &PCWSTR,
        _: u32,
        _: HRESULT,
        _: Ref<IShellItem>,
    ) -> Result<()> {
        Ok(())
    }
    fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
        Ok(())
    }
    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn veto_permanent_deletion_and_require_a_recycled_item() {
        let progress = ComObject::new(RecycleOnly::default());
        let sink = progress.to_interface::<IFileOperationProgressSink>();
        // SAFETY: Our callback ignores the source. A null destination
        // represents a move without a confirmed Recycle Bin item.
        unsafe {
            assert!(sink.PreDeleteItem(0, None).is_err());
            let flags = TSF_DELETE_RECYCLE_IF_POSSIBLE.0.cast_unsigned();
            sink.PreDeleteItem(flags, None).unwrap();
            sink.PostDeleteItem(flags, None, S_OK, None).unwrap();
        }
        assert!(!progress.get().recycled.load(Ordering::Acquire));
    }
}
