//! What runs on the disks of the storages. One may stop answering (a dead
//! network mount): calls to it hang, for days if need be, and nothing can end
//! them. Then nobody shall wait for it for long, nor anybody for anything else.

use crate::error::{Error, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

/// How long a call may get nowhere until its disk counts as not answering. One
/// that has been asleep takes 10 to 20 seconds to start.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Calls at a time on one disk. Those that hang keep their threads, of which
/// there are 512 for everything, the database included.
const PLACES: usize = 16;

/// Pictures at a time that one disk may have in memory for their thumbnails.
const PICTURES: usize = 4;

/// The disks in use, by the root folder of the storage: one that is moved
/// elsewhere does not wait for its old place.
pub struct Disks {
    patience: Duration,
    by_root: Mutex<HashMap<String, Arc<Disk>>>,
}

pub struct Disk {
    root: String,
    patience: Duration,
    places: Arc<Semaphore>,
    pictures: Arc<Semaphore>,
    running: Mutex<Vec<Call>>,
}

/// When a call last got on.
type Call = Arc<Mutex<Instant>>;

thread_local! {
    /// The call this thread is busy with.
    static CALL: RefCell<Option<Call>> = const { RefCell::new(None) };
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The disk has just answered: work that takes many looks at it (a big folder,
/// say) may take as long as it needs.
pub fn answers() {
    CALL.with_borrow(|call| {
        if let Some(call) = call {
            *lock(call) = Instant::now();
        }
    });
}

impl Disks {
    pub fn new(patience: Duration) -> Self {
        Disks {
            patience,
            by_root: Mutex::default(),
        }
    }

    pub fn at(&self, root: &str) -> Arc<Disk> {
        let new = || {
            Arc::new(Disk {
                root: root.into(),
                patience: self.patience,
                places: Arc::new(Semaphore::new(PLACES)),
                pictures: Arc::new(Semaphore::new(PICTURES)),
                running: Mutex::default(),
            })
        };
        let mut disks = lock(&self.by_root);
        disks.entry(root.into()).or_insert_with(new).clone()
    }
}

impl Disk {
    /// Runs `work`, which uses this disk, on a blocking thread.
    pub async fn run<T, F>(self: &Arc<Self>, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let done = async {
            let place = self.places.clone().acquire_owned().await;
            let (disk, place) = (self.clone(), place.map_err(Error::internal)?);
            spawn_blocking(move || {
                // Until it really returns, also if nobody waits for it any more.
                let _running = Running::start(disk, place);
                work()
            })
            .await
            .map_err(Error::internal)?
        };
        self.wait(done).await?
    }

    /// Leave to have one more whole picture from this disk in memory.
    pub async fn picture(&self) -> Result<OwnedSemaphorePermit> {
        let place = self.pictures.clone().acquire_owned();
        self.wait(place).await?.map_err(Error::internal)
    }

    /// Waits for `done`, which takes this disk, unless a call hangs there: then
    /// it fails at once, until that call returns.
    async fn wait<T>(&self, done: impl Future<Output = T>) -> Result<T> {
        let mut done = pin!(done);
        loop {
            let left = self.patience.saturating_sub(self.silence());
            if left.is_zero() {
                tracing::warn!("the disk of the storage at {} does not answer", self.root);
                return Err(Error::NotAnswering);
            }
            if let Ok(done) = timeout(left, &mut done).await {
                return Ok(done);
            }
        }
    }

    /// For how long the slowest call has got nowhere.
    fn silence(&self) -> Duration {
        let running = lock(&self.running);
        let silences = running.iter().map(|call| lock(call).elapsed());
        silences.max().unwrap_or_default()
    }
}

/// Counts a call as running, on the thread it runs on.
struct Running {
    disk: Arc<Disk>,
    call: Call,
    _place: OwnedSemaphorePermit,
}

impl Running {
    fn start(disk: Arc<Disk>, place: OwnedSemaphorePermit) -> Self {
        let call = Arc::new(Mutex::new(Instant::now()));
        lock(&disk.running).push(call.clone());
        CALL.set(Some(call.clone()));
        Running {
            disk,
            call,
            _place: place,
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        CALL.set(None);
        lock(&self.disk.running).retain(|call| !Arc::ptr_eq(call, &self.call));
    }
}
