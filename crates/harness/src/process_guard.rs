//! Cross-platform process-tree lifecycle guard.
//!
//! On Windows, attaches the spawned child to an anonymous Job Object configured
//! with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Closing the handle terminates the
//! entire nested process tree (including DSH, PowerShell, and Godot children)
//! even if the parent server crashes or exits unexpectedly.
use std::process::Stdio;

#[cfg(windows)]
mod imp {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;
    use std::ptr::null_mut;

    type Handle = *mut c_void;

    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn OpenProcess(dw_desired_access: u32, b_inherit_handle: i32, dw_process_id: u32)
            -> Handle;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> i32;
        fn TerminateJobObject(h_job: Handle, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
    }

    pub struct ProcessTreeGuard {
        job: Option<Handle>,
        fallback_pid: Option<u32>,
    }

    // Win32 job handles are kernel objects safe to transfer/close across threads.
    unsafe impl Send for ProcessTreeGuard {}
    unsafe impl Sync for ProcessTreeGuard {}

    impl ProcessTreeGuard {
        pub fn attach(pid: Option<u32>) -> Self {
            let Some(pid) = pid else {
                return Self {
                    job: None,
                    fallback_pid: None,
                };
            };
            match create_and_assign_job(pid) {
                Some(job) => Self {
                    job: Some(job),
                    fallback_pid: None,
                },
                None => Self {
                    job: None,
                    fallback_pid: Some(pid),
                },
            }
        }

        pub fn is_job_attached(&self) -> bool {
            self.job.is_some()
        }

        /// Mark the direct child as already exited. Keeps the Job Object handle
        /// so `Drop` still sweeps any orphaned grandchildren cleanly, while
        /// disabling redundant `taskkill` fallback.
        pub fn defuse(&mut self) {
            self.fallback_pid = None;
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            if let Some(job) = self.job.take() {
                unsafe {
                    let _ = TerminateJobObject(job, 1);
                    let _ = CloseHandle(job);
                }
            }
            if let Some(pid) = self.fallback_pid.take() {
                kill_process_tree_fallback(pid);
            }
        }
    }

    fn create_and_assign_job(pid: u32) -> Option<Handle> {
        unsafe {
            let job = CreateJobObjectW(null_mut(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc.is_null() {
                CloseHandle(job);
                return None;
            }
            let assigned = AssignProcessToJobObject(job, proc);
            CloseHandle(proc);
            if assigned == 0 {
                CloseHandle(job);
                return None;
            }
            Some(job)
        }
    }

    fn kill_process_tree_fallback(pid: u32) {
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        });
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;

    pub struct ProcessTreeGuard {
        pid: Option<u32>,
    }

    impl ProcessTreeGuard {
        pub fn attach(pid: Option<u32>) -> Self {
            Self { pid }
        }

        pub fn is_job_attached(&self) -> bool {
            false
        }

        pub fn defuse(&mut self) {
            self.pid = None;
        }
    }

    impl Drop for ProcessTreeGuard {
        fn drop(&mut self) {
            if let Some(pid) = self.pid.take() {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
}

pub use imp::ProcessTreeGuard;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn job_object_terminates_child_and_grandchild_on_drop() {
        use std::os::windows::process::CommandExt;
        use std::time::{Duration, Instant};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let marker = std::env::temp_dir().join(format!(
            "ai-company-job-test-{}.pid",
            uuid::Uuid::new_v4().simple()
        ));
        let ps = format!(
            "$gc = Start-Process -FilePath 'powershell.exe' -ArgumentList '-NoProfile','-Command','Start-Sleep -Seconds 60' -WindowStyle Hidden -PassThru; \
             Set-Content -Path '{}' -Value $gc.Id -Encoding Ascii; \
             Start-Sleep -Seconds 60",
            marker.display()
        );
        let mut child = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &ps])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn powershell");
        let guard = ProcessTreeGuard::attach(Some(child.id()));
        assert!(
            guard.is_job_attached(),
            "expected Windows Job Object attach"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let grandchild_pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&marker) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for grandchild pid"
            );
            std::thread::sleep(Duration::from_millis(100));
        };

        // Dropping guard must kill both parent and grandchild synchronously via Job Object.
        drop(guard);
        let _ = child.wait();
        let _ = std::fs::remove_file(&marker);

        let check_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out = std::process::Command::new("tasklist")
                .args(["/FI", &format!("PID eq {grandchild_pid}"), "/NH"])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .expect("tasklist");
            let stdout = String::from_utf8_lossy(&out.stdout);
            if !stdout.contains(&grandchild_pid.to_string()) {
                break;
            }
            assert!(
                Instant::now() < check_deadline,
                "grandchild PID {grandchild_pid} survived Job Object drop"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
