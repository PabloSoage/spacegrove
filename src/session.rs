//! A scan running in the background, for the interactive front ends.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;

use spacegrove::scan::{self, Options, Progress, Scan};

pub struct Running {
    pub progress: Arc<Progress>,
    rx: Receiver<anyhow::Result<Scan>>,
}

impl Running {
    /// `wake` runs when the scan ends, to repaint.
    pub fn start(paths: Vec<PathBuf>, opts: Options, wake: impl FnOnce() + Send + 'static) -> Self {
        let progress = Arc::new(Progress::default());
        let (tx, rx) = mpsc::channel();
        let p = progress.clone();
        std::thread::spawn(move || {
            let _ = tx.send(scan::scan(&paths, &opts, &p));
            wake();
        });
        Running { progress, rx }
    }

    pub fn poll(&self) -> Option<anyhow::Result<Scan>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("the scan stopped"))),
        }
    }

    pub fn cancel(&self) {
        self.progress
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
