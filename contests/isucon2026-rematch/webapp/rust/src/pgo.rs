//! SIGTERM does not run LLVM's atexit writer. Training is flushed explicitly
//! after the benchmark. The feature stays on in profile-use builds so Cargo's
//! feature selection and the application's entry point remain the same.

pub(super) fn start() -> std::io::Result<()> {
    #[cfg(pgo_instrumented)]
    instrumented::start()?;
    Ok(())
}

#[cfg(pgo_instrumented)]
mod instrumented {
    use tokio::signal::unix::{SignalKind, signal};

    unsafe extern "C" {
        fn __llvm_profile_dump() -> std::ffi::c_int;
    }

    pub(super) fn start() -> std::io::Result<()> {
        let mut requests = signal(SignalKind::user_defined2())?;
        eprintln!("pgo: SIGUSR2 dump ready (one training run per process)");
        tokio::spawn(async move {
            let mut dumped = false;
            while requests.recv().await.is_some() {
                if dumped {
                    eprintln!("pgo: already dumped; restart before another training run");
                    continue;
                }
                // No file IO occurs in the OS signal handler. Only this task
                // calls dump; LLVM also suppresses its later atexit write.
                let result = tokio::task::spawn_blocking(|| {
                    // SAFETY: -Cprofile-generate links the matching LLVM runtime.
                    unsafe { __llvm_profile_dump() }
                })
                .await;
                match result {
                    Ok(0) => {
                        dumped = true;
                        eprintln!("pgo: profile dumped");
                    }
                    other => eprintln!("pgo: profile dump failed: {other:?}"),
                }
            }
        });
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        #[tokio::test]
        #[ignore = "run alone with profile-generate and a fresh LLVM_PROFILE_FILE"]
        async fn signal_flushes_profile_without_exiting() {
            let path = std::env::var("LLVM_PROFILE_FILE").expect("test profile path");
            assert!(path.starts_with("/tmp/isureal-pgo-test-"));
            assert!(!path.contains('%'), "test uses a literal unique path");
            assert_eq!(std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0), 0);
            super::start().unwrap();
            // SAFETY: this isolated test sends a signal only to its own process
            // after registering the listener, never to a deployed service.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGUSR2) }, 0);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("profile must be written while the process remains alive");
        }
    }
}
