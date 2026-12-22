//! Shared process isolation helpers for Windows (Job Objects) and Unix (Process Groups).

#[cfg(unix)]
unsafe extern "C" {
    fn kill(process_group: i32, signal: i32) -> i32;
}

/// Terminate all processes belonging to the dedicated process group whose ID is `process_id`.
#[cfg(unix)]
pub fn terminate_process_group(process_id: u32) {
    const SIGKILL: i32 = 9;
    let Ok(process_group) = i32::try_from(process_id) else {
        return;
    };
    // SAFETY: caller contract: child processes were spawned in a dedicated process
    // group where the group ID matches `process_id`. A negative PID targets only that
    // process group.
    unsafe {
        let _ = kill(-process_group, SIGKILL);
    }
}

/// Windows Job Object guard configured with `KILL_ON_JOB_CLOSE`.
#[cfg(windows)]
pub struct ProcessJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl ProcessJob {
    /// Creates an unnamed Job Object configured with `KILL_ON_JOB_CLOSE`.
    pub fn new() -> Result<Self, String> {
        use std::ptr;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        // SAFETY: null security attributes and name request an unnamed job
        // object with default security for this process.
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!("cannot create job object: Windows error {error}"));
        }
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = match u32::try_from(std::mem::size_of_val(&limits)) {
            Ok(size) => size,
            Err(_) => {
                // SAFETY: handle is the live job handle returned above.
                unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
                return Err("job information size overflow".to_owned());
            }
        };
        // SAFETY: `limits` has the layout required by the information class and
        // remains alive for this synchronous call.
        let configured = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size,
            )
        };
        if configured == 0 {
            // SAFETY: handle is the live job handle returned above.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
            let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!(
                "cannot configure job object: Windows error {error}"
            ));
        }
        Ok(Self(handle))
    }

    /// Assign a spawned child process to this Job Object using its live handle.
    ///
    /// Using `as_raw_handle()` avoids the `OpenProcess(pid)` race and PID-reuse
    /// hazards. On Windows, `AssignProcessToJobObject` can return
    /// `ERROR_ACCESS_DENIED` (5) or `ERROR_INVALID_PARAMETER` (87) when a very
    /// short-lived child exits between `spawn()` and job assignment; treat those
    /// as benign only after confirming the child handle is already signaled.
    pub fn assign_child(&self, child: &std::process::Child) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, HANDLE, WAIT_OBJECT_0,
        };
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        const EXIT_CONFIRM_WAIT_MS: u32 = 250;
        let process: HANDLE = child.as_raw_handle();
        // SAFETY: `self.0` is a live job handle and `process` is the live
        // process handle owned by `child` for the duration of this call.
        let assigned = unsafe { AssignProcessToJobObject(self.0, process) };
        if assigned != 0 {
            return Ok(());
        }
        // SAFETY: GetLastError reads the calling thread's error from the failed
        // Win32 call immediately above.
        let error = unsafe { GetLastError() };
        if matches!(error, ERROR_ACCESS_DENIED | ERROR_INVALID_PARAMETER) {
            // SAFETY: `process` is still owned by `child` and valid to wait on.
            let exited =
                unsafe { WaitForSingleObject(process, EXIT_CONFIRM_WAIT_MS) } == WAIT_OBJECT_0;
            if is_benign_job_assign_error(error, exited) {
                return Ok(());
            }
        }
        Err(format!(
            "cannot assign process to job: Windows error {error}"
        ))
    }

    /// Explicitly terminate all processes in this job.
    pub fn terminate(&self) {
        // SAFETY: self.0 is the live job handle owned by this guard.
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) };
    }
}

#[cfg(any(windows, test))]
fn is_benign_job_assign_error(error: u32, exited: bool) -> bool {
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    exited && matches!(error, ERROR_ACCESS_DENIED | ERROR_INVALID_PARAMETER)
}

#[cfg(windows)]
impl Drop for ProcessJob {
    fn drop(&mut self) {
        // KILL_ON_JOB_CLOSE terminates any remaining descendants.
        // SAFETY: self.0 is the live handle owned by this guard.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::is_benign_job_assign_error;

    #[test]
    fn only_exited_access_denied_or_invalid_param_are_benign_job_errors() {
        assert!(is_benign_job_assign_error(5, true));
        assert!(is_benign_job_assign_error(87, true));
        assert!(!is_benign_job_assign_error(5, false));
        assert!(!is_benign_job_assign_error(87, false));
        assert!(!is_benign_job_assign_error(6, true));
    }
}
