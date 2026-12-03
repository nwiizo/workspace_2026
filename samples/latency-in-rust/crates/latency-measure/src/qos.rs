//! Thread quality-of-service classes on macOS.
//!
//! macOS cannot pin a thread to a core. The QoS class is the supported way
//! to influence placement: background work is kept on the efficiency cores,
//! while user-interactive work may run on the performance cores. On other
//! platforms these calls do nothing.

use std::io;

/// QoS classes used by the experiments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Qos {
    UserInteractive,
    Default,
    Background,
}

/// Sets the QoS class of the calling thread.
#[cfg(target_os = "macos")]
pub fn set_current_thread_qos(qos: Qos) -> io::Result<()> {
    let class = match qos {
        Qos::UserInteractive => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        Qos::Default => libc::qos_class_t::QOS_CLASS_DEFAULT,
        Qos::Background => libc::qos_class_t::QOS_CLASS_BACKGROUND,
    };
    // SAFETY: the call only changes scheduling attributes of the calling
    // thread and takes plain values; 0 is the documented default priority.
    let status = unsafe { libc::pthread_set_qos_class_self_np(class, 0) };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(status))
    }
}

/// Sets the QoS class of the calling thread (no-op off macOS).
#[cfg(not(target_os = "macos"))]
pub fn set_current_thread_qos(_qos: Qos) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_class_can_be_applied_to_a_thread() {
        for qos in [Qos::Background, Qos::Default, Qos::UserInteractive] {
            std::thread::spawn(move || set_current_thread_qos(qos))
                .join()
                .expect("thread finishes")
                .expect("QoS class is accepted");
        }
    }
}
