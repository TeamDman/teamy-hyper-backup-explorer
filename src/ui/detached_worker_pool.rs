use eyre::eyre;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
#[cfg(not(windows))]
use std::thread;

type Job = Box<dyn FnOnce() + Send + 'static>;

#[derive(Debug)]
pub(crate) struct DetachedWorkerPool {
    sender: Option<mpsc::Sender<Job>>,
}

impl DetachedWorkerPool {
    pub(crate) fn new(thread_count: usize, thread_name: &'static str) -> eyre::Result<Self> {
        let thread_count = thread_count.max(1);
        let (sender, receiver) = mpsc::channel::<Job>();
        let receiver = Arc::new(Mutex::new(receiver));

        for thread_index in 0..thread_count {
            spawn_detached_worker(thread_name, thread_index, Arc::clone(&receiver))?;
        }

        Ok(Self {
            sender: Some(sender),
        })
    }

    pub(crate) fn spawn(&self, job: impl FnOnce() + Send + 'static) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(Box::new(job));
        }
    }
}

impl Drop for DetachedWorkerPool {
    fn drop(&mut self) {
        self.sender.take();
    }
}

fn worker_loop(receiver: Arc<Mutex<mpsc::Receiver<Job>>>) {
    loop {
        let job = {
            let Ok(receiver) = receiver.lock() else {
                break;
            };
            receiver.recv()
        };
        match job {
            Ok(job) => job(),
            Err(_) => break,
        }
    }
}

#[cfg(windows)]
fn spawn_detached_worker(
    _thread_name: &'static str,
    _thread_index: usize,
    receiver: Arc<Mutex<mpsc::Receiver<Job>>>,
) -> eyre::Result<()> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::CreateThread;
    use windows_core::Owned;

    struct ThreadStart {
        receiver: Arc<Mutex<mpsc::Receiver<Job>>>,
    }

    unsafe extern "system" fn detached_worker_thread(parameter: *mut core::ffi::c_void) -> u32 {
        let start = unsafe { Box::from_raw(parameter.cast::<ThreadStart>()) };
        worker_loop(start.receiver);
        0
    }

    let start = Box::new(ThreadStart {
        receiver,
    });
    let parameter = Box::into_raw(start).cast::<core::ffi::c_void>();
    let handle = unsafe {
        CreateThread(
            None,
            0,
            Some(detached_worker_thread),
            Some(parameter.cast_const()),
            Default::default(),
            None,
        )
    };
    match handle {
        Ok(handle) => {
            let _owned: Owned<HANDLE> = unsafe { Owned::new(handle) };
            Ok(())
        }
        Err(error) => {
            let _ = unsafe { Box::from_raw(parameter.cast::<ThreadStart>()) };
            Err(eyre!("Failed to create detached worker thread: {error}"))
        }
    }
}

#[cfg(not(windows))]
fn spawn_detached_worker(
    thread_name: &'static str,
    thread_index: usize,
    receiver: Arc<Mutex<mpsc::Receiver<Job>>>,
) -> eyre::Result<()> {
    thread::Builder::new()
        .name(format!("{thread_name}-{thread_index}"))
        .spawn(move || worker_loop(receiver))
        .map(drop)
        .map_err(|error| eyre!("Failed to create detached worker thread: {error}"))
}