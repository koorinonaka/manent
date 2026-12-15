use windows::Win32::Media::MediaFoundation::{
    MF_VERSION, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
};
use windows::core::Result;

/// 成功した `MFStartup` に対応する `MFShutdown` を一度だけ呼ぶ。
pub(crate) struct Mf(());

impl Mf {
    pub(crate) fn start() -> Result<Self> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)? };
        Ok(Self(()))
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}
