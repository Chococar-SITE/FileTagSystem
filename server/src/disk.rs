//! What runs on the disks of the storages. One may stop answering (a dead
//! network mount): calls to it hang, for days if need be, and nothing can end
//! them. Then nobody shall wait for it for long, nor anybody for anything else.

use crate::error::{Error, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::spawn_blocking;
use tokio::time::timeout;

/// How long a call may get nowhere until its disk counts as not answering. One
/// that has been asleep takes 10 to 20 seconds to start.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Calls at a time on one disk, and on all together. Those that hang keep their
/// threads, of which there are 512 for everything, the database included.
const PLACES: usize = 16;
const ALL_PLACES: usize = 256;

/// Pictures at a time that one disk may have in memory for their thumbnails,
/// and the MiB that those of all disks may take there.
const PICTURES: usize = 4;
const ALL_PICTURES_MIB: usize = 400;

/// Programs at a time that make thumbnails of files on one disk, and on all
/// together, with those that hang.
const PROGRAMS: usize = 2;
const ALL_PROGRAMS: usize = 32;

/// Lists of what is in a ZIP file that one disk may make at a time, and all
/// together, with those that hang: the index of a crafted one takes up to about
/// 100 MiB of memory.
const LISTINGS: usize = 2;
const ALL_LISTINGS: usize = 32;

/// The disks in use, by the root folder of the storage: one that is moved
/// elsewhere does not wait for its old place.
pub struct Disks {
    patience: Duration,
    places: Arc<Semaphore>,
    pictures: Arc<Semaphore>,
    programs: Arc<Semaphore>,
    listings: Arc<Semaphore>,
    by_root: Mutex<HashMap<String, Arc<Disk>>>,
}

pub struct Disk {
    root: String,
    patience: Duration,
    places: Share,
    pictures: Share,
    programs: Share,
    listings: Share,
    /// How many of them hang.
    hanging: AtomicUsize,
    running: Mutex<Vec<Call>>,
}

/// What one disk may take, and what all may take together.
struct Share {
    own: Arc<Semaphore>,
    all: Arc<Semaphore>,
}

/// Something taken of a [`Share`], until this is dropped.
pub type Taken = (OwnedSemaphorePermit, OwnedSemaphorePermit);

/// When a call last got on, unless it is through with the disk.
type Call = Arc<Mutex<Option<Instant>>>;

thread_local! {
    /// The call this thread is busy with, and its disk.
    static CALL: RefCell<Option<(Arc<Disk>, Call)>> = const { RefCell::new(None) };
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn note(at: Option<Instant>) {
    CALL.with_borrow(|call| {
        if let Some((_, call)) = call {
            *lock(call) = at;
        }
    });
}

/// The disk has just answered: work that takes many looks at it (a big folder,
/// say) may take as long as it needs.
pub fn answers() {
    note(Some(Instant::now()));
}

/// One look at the disk by work that otherwise does not count (see
/// [`Disk::run_beside`]).
pub fn look<T>(work: impl FnOnce() -> T) -> T {
    answers();
    let found = work();
    finished();
    found
}

/// The rest of this call is only computing, for which no disk is to blame.
pub fn finished() {
    note(None);
}

/// A file, or what reads from one. It may outlive the call that opened it: then
/// closing it is one more call, as that may hang, too.
pub struct Held<T: Send + 'static> {
    /// Taken only when it is given up.
    value: Option<T>,
    disk: Option<Arc<Disk>>,
}

/// Keeps `value`, of the disk that this thread is busy with.
pub fn hold<T: Send + 'static>(value: T) -> Held<T> {
    let disk = CALL.with_borrow(|call| Some(call.as_ref()?.0.clone()));
    let value = Some(value);
    Held { value, disk }
}

impl<T: Send + 'static> Held<T> {
    pub fn map<U: Send + 'static>(mut self, f: impl FnOnce(T) -> U) -> Held<U> {
        Held {
            value: self.value.take().map(f),
            disk: self.disk.take(),
        }
    }
}

impl<T: Send + 'static> Deref for Held<T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.value.as_ref().expect("there until the end")
    }
}

impl<T: Send + 'static> DerefMut for Held<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_mut().expect("there until the end")
    }
}

impl<T: Send + 'static> Drop for Held<T> {
    fn drop(&mut self) {
        if CALL.with_borrow(Option::is_some) {
            return; // The file is closed here.
        }
        let (value, disk) = (self.value.take(), self.disk.take());
        let (Some(value), Some(disk), Ok(runtime)) = (value, disk, Handle::try_current()) else {
            return;
        };
        runtime.spawn(async move {
            // However long that takes: giving up would close it here.
            let place = disk.places.take(1).await;
            spawn_blocking(move || {
                let _running = Running::start(disk, Call::default(), place.ok());
                answers();
                drop(value);
            });
        });
    }
}

impl Share {
    fn new(own: usize, all: &Arc<Semaphore>) -> Self {
        Share {
            own: Arc::new(Semaphore::new(own)),
            all: all.clone(),
        }
    }

    /// One of its own, then `n` of those for all.
    async fn take(&self, n: u32) -> Result<Taken> {
        let own = self.own.clone().acquire_owned().await;
        let own = own.map_err(Error::internal)?;
        let all = self.all.clone().acquire_many_owned(n).await;
        Ok((own, all.map_err(Error::internal)?))
    }
}

impl Disks {
    pub fn new(patience: Duration) -> Self {
        Disks {
            patience,
            places: Arc::new(Semaphore::new(ALL_PLACES)),
            pictures: Arc::new(Semaphore::new(ALL_PICTURES_MIB)),
            programs: Arc::new(Semaphore::new(ALL_PROGRAMS)),
            listings: Arc::new(Semaphore::new(ALL_LISTINGS)),
            by_root: Mutex::default(),
        }
    }

    pub fn at(&self, root: &str) -> Arc<Disk> {
        let new = || {
            Arc::new(Disk {
                root: root.into(),
                patience: self.patience,
                places: Share::new(PLACES, &self.places),
                pictures: Share::new(PICTURES, &self.pictures),
                programs: Share::new(PROGRAMS, &self.programs),
                listings: Share::new(LISTINGS, &self.listings),
                hanging: AtomicUsize::new(0),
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
            let (disk, place) = (self.clone(), self.places.take(1).await?);
            spawn_blocking(move || {
                // Until it really returns, also if nobody waits for it any more.
                let _running = Running::start(disk, Call::default(), Some(place));
                answers();
                work()
            })
            .await
            .map_err(Error::internal)?
        };
        self.wait(done, || self.silence()).await?
    }

    /// Runs `work` that may take hours, since it waits for somebody who takes
    /// what it makes. It has none of the places: the caller lets only a few run.
    /// Only while it takes a [`look`] is the disk to blame for its silence, and
    /// only its own silence ends the wait for it, as for a file being sent.
    pub async fn run_beside<T, F>(self: &Arc<Self>, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        let (disk, call) = (self.clone(), Call::default());
        let own = call.clone();
        let done = spawn_blocking(move || {
            let _running = Running::start(disk, own, None);
            work()
        });
        let done = self.wait(done, || silence(&call)).await?;
        done.map_err(Error::internal)?
    }

    /// Leave to have one more picture from this disk, of `size` bytes, in memory.
    pub async fn picture(&self, size: u64) -> Result<Taken> {
        let mib = u32::try_from(size.div_ceil(1 << 20)).map_err(Error::internal)?;
        self.wait(self.pictures.take(mib), || self.silence())
            .await?
    }

    /// Leave to have the index of one more ZIP file on this disk in memory.
    pub async fn listing(&self) -> Result<Taken> {
        self.wait(self.listings.take(1), || self.silence()).await?
    }

    /// Leave to have one more program make a thumbnail of a file on this disk.
    /// Fails at once if all of them hang.
    pub async fn program(self: &Arc<Self>) -> Result<Program> {
        if self.hanging.load(SeqCst) >= PROGRAMS {
            return Err(Error::NotAnswering);
        }
        let place = self.wait(self.programs.take(1), || self.silence()).await?;
        Ok(Program {
            _place: place?,
            hangs: AtomicBool::new(false),
            disk: self.clone(),
        })
    }

    /// The same for a program that makes the thumbnail of a picture which is
    /// in memory already, by the `leave` for that (see [`Disk::picture`]). It
    /// keeps that for a place, and so does not wait for videos and PDFs.
    pub fn drawing(self: &Arc<Self>, leave: Taken) -> Result<Program> {
        if self.hanging.load(SeqCst) >= PROGRAMS {
            return Err(Error::NotAnswering);
        }
        Ok(Program {
            _place: leave,
            hangs: AtomicBool::new(false),
            disk: self.clone(),
        })
    }

    /// Waits for `done`, which takes this disk, unless a call hangs there, by
    /// its `silence`: then it fails at once, until that call returns.
    async fn wait<T>(
        &self,
        done: impl Future<Output = T>,
        silence: impl Fn() -> Duration,
    ) -> Result<T> {
        let mut done = pin!(done);
        loop {
            let left = self.patience.saturating_sub(silence());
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
        running.iter().map(silence).max().unwrap_or_default()
    }
}

/// The place of a program, until that is gone.
pub struct Program {
    disk: Arc<Disk>,
    hangs: AtomicBool,
    _place: Taken,
}

impl Program {
    /// It does not end when it is told to. That may be the fault of another
    /// disk (see `transcode::picture`), so calls to this one go on.
    pub fn hangs(&self) {
        if !self.hangs.swap(true, SeqCst) {
            self.disk.hanging.fetch_add(1, SeqCst);
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if *self.hangs.get_mut() {
            self.disk.hanging.fetch_sub(1, SeqCst);
        }
    }
}

/// For how long a call has got nowhere.
fn silence(call: &Call) -> Duration {
    lock(call).map_or(Duration::ZERO, |at| at.elapsed())
}

/// Counts a call as running, on the thread it runs on.
struct Running {
    disk: Arc<Disk>,
    call: Call,
    _place: Option<Taken>,
}

impl Running {
    fn start(disk: Arc<Disk>, call: Call, place: Option<Taken>) -> Self {
        lock(&disk.running).push(call.clone());
        CALL.set(Some((disk.clone(), call.clone())));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;
    use tokio::task::JoinSet;
    use tokio::time::sleep;

    const MOMENT: Duration = Duration::from_millis(500);

    /// Many storages on one dead mount leave threads for the database.
    #[tokio::test]
    async fn all_disks_together_leave_threads() {
        let disks = Disks::new(PATIENCE);
        let (release, dead) = channel::<()>();
        let (dead, hanging) = (Arc::new(Mutex::new(dead)), Arc::new(AtomicUsize::new(0)));
        let mut calls = JoinSet::new();
        for i in 0..40 * PLACES {
            let disk = disks.at(&(i % 40).to_string());
            let (dead, hanging) = (dead.clone(), hanging.clone());
            calls.spawn(async move {
                let hang = move || {
                    hanging.fetch_add(1, Ordering::Relaxed);
                    Ok(lock(&dead).recv().is_ok())
                };
                disk.run(hang).await
            });
        }
        sleep(MOMENT).await;
        assert_eq!(hanging.load(Ordering::Relaxed), ALL_PLACES);
        let other = timeout(MOMENT, spawn_blocking(|| ())).await;
        drop(release);
        assert!(other.is_ok());
        assert!(calls.join_all().await.iter().all(Result::is_ok));
    }

    /// Of however many disks, pictures take only so much memory.
    #[tokio::test]
    async fn pictures_share_the_memory() {
        let disks = Disks::new(PATIENCE);
        let mut taken = Vec::new();
        for i in 0..40 {
            let disk = disks.at(&(i % 10).to_string());
            if let Ok(picture) = timeout(MOMENT / 50, disk.picture(50 << 20)).await {
                taken.push(picture.unwrap());
            }
        }
        assert_eq!(taken.len(), 8);
        taken.pop();
        let next = timeout(MOMENT, disks.at("9").picture(50 << 20)).await;
        assert!(next.is_ok());
    }

    /// A file that cannot be closed holds up nobody but its own disk.
    #[tokio::test]
    async fn closing_may_hang() {
        struct Hangs(std::sync::mpsc::Receiver<()>);
        impl Drop for Hangs {
            fn drop(&mut self) {
                let _ = self.0.recv();
            }
        }
        let disk = Disks::new(MOMENT).at("");
        let (release, dead) = channel();
        let file = disk.run(move || Ok(hold(Hangs(dead)))).await.unwrap();
        // By itself, this thread would wait here for good.
        drop(file.map(|file| (file, "and what reads it")));
        sleep(2 * MOMENT).await;
        let other = disk.run(|| Ok(())).await;
        assert!(matches!(other, Err(Error::NotAnswering)));
        drop(release);
        sleep(MOMENT).await;
        assert!(disk.run(|| Ok(())).await.is_ok());
    }

    /// Nobody waits for programs that hang, but the disk may be used.
    #[tokio::test]
    async fn programs_may_hang() {
        let disk = Disks::new(PATIENCE).at("");
        let (first, second) = (disk.program().await, disk.program().await);
        let waits = timeout(MOMENT / 5, disk.program()).await;
        assert!(waits.is_err());
        for program in [&first, &second] {
            program.as_ref().ok().unwrap().hangs();
        }
        let next = timeout(MOMENT, disk.program()).await.unwrap();
        assert!(matches!(next, Err(Error::NotAnswering)));
        assert!(disk.run(|| Ok(())).await.is_ok());
        drop(first);
        assert!(disk.program().await.is_ok());
    }

    /// Programs for pictures do not wait for the others, and keep the leave
    /// that their picture has.
    #[tokio::test]
    async fn pictures_have_programs_of_their_own() {
        let disk = Disks::new(PATIENCE).at("");
        let all = PICTURES + PROGRAMS;
        let pictures = async || {
            let mut taken = Vec::new();
            while let Ok(picture) = timeout(MOMENT / 50, disk.picture(1)).await {
                taken.push(picture.unwrap());
            }
            taken
        };
        let (first, second) = (disk.program().await, disk.program().await);
        let mut programs = Vec::new();
        for picture in pictures().await {
            programs.push(disk.drawing(picture).unwrap());
        }
        assert_eq!(programs.len(), PICTURES);
        assert!(pictures().await.is_empty());
        // One that hangs is one of the disk's.
        programs[0].hangs();
        first.as_ref().unwrap().hangs();
        programs.truncate(2);
        let more = pictures().await;
        assert_eq!(more.len(), PICTURES - 2);
        for picture in more {
            assert!(matches!(disk.drawing(picture), Err(Error::NotAnswering)));
        }
        drop((first, second));
        let picture = disk.picture(1).await.unwrap();
        assert!(disk.drawing(picture).is_ok());
        drop(programs);
        assert_eq!(pictures().await.len() + PROGRAMS, all);
    }

    /// Long computing is no silence of the disk.
    #[tokio::test]
    async fn computing_is_not_hanging() {
        let disk = Disks::new(MOMENT).at("");
        let long = disk.run(|| {
            finished();
            std::thread::sleep(3 * MOMENT);
            Ok(())
        });
        let look = async {
            sleep(2 * MOMENT).await;
            disk.run(|| Ok(())).await
        };
        let (long, look) = tokio::join!(long, look);
        assert!(long.is_ok() && look.is_ok());
    }
}
