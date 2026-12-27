// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything this program starts, as one: when it is ended, so are they. VIctory's launcher only knows this program.
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;

use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, QueryInformationJobObject,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

pub struct Family(OwnedHandle);

/// (Never let go: with its last handle all of it ends, this process too, before it has said how it went.)
static OURS: std::sync::OnceLock<Family> = std::sync::OnceLock::new();

pub fn begin() -> io::Result<()> {
    let _ = OURS.set(Family::new()?);
    Ok(())
}

pub fn ours() -> Option<&'static Family> {
    OURS.get()
}

impl Family {
    /// This process is the first of it, and whatever it starts belongs to it.
    fn new() -> io::Result<Self> {
        // SAFETY: plain calls. The handle is ours and valid, the structure as long as said.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let family = Self(OwnedHandle::from_raw_handle(job));
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const limits).cast(), size_of_val(&limits) as u32) == 0
                || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(family)
        }
    }

    fn members(&self) -> u32 {
        let mut said = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: a query into our own structure of the size it is for.
        let known = unsafe {
            QueryInformationJobObject(self.0.as_raw_handle(), JobObjectBasicAccountingInformation, (&raw mut said).cast(), size_of_val(&said) as u32, std::ptr::null_mut())
        };
        if known != 0 { said.ActiveProcesses } else { 1 }
    }

    /// The game can begin anew: it starts itself again and ends. So the last of them is waited for, not the first.
    pub fn until_alone(&self) {
        while self.members() > 1 {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}
