//! One running copy per Windows user: a second start brings the first window to the front.
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const NAME: windows::core::PCWSTR = windows::core::w!("Local\\HermesLightNative.Show");

/// `None` when another copy runs and was asked to show itself. Otherwise a stream of such requests.
pub fn claim() -> Option<UnboundedReceiver<()>> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

    let (tx, rx) = unbounded_channel();
    // A test copy with its own data folder runs beside the normal one.
    if std::env::var_os("HERMES_LIGHT_DATA").is_some() {
        return Some(rx);
    }
    // SAFETY: plain calls with a static name; the handle stays open for the life of the process.
    let event = match unsafe { CreateEventW(None, false, false, NAME) } {
        Ok(event) => event,
        Err(error) => {
            log::warn!("cannot check for a running copy: {error}");
            return Some(rx);
        }
    };
    // SAFETY: as above.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetEvent(event);
        }
        return None;
    }
    let event = event.0 as usize;
    let _ = std::thread::Builder::new().name("show".into()).spawn(move || {
        let event = windows::Win32::Foundation::HANDLE(event as *mut _);
        // SAFETY: the handle is never closed.
        while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
            if tx.send(()).is_err() {
                break;
            }
        }
    });
    Some(rx)
}
