use super::*;
use std::collections::BTreeSet;

/// What a test reads back from, and steers, a [`TempCgroupFs`].
#[derive(Debug, Default, Clone)]
pub struct Steer {
    /// Every write, in order: the file and its text.
    pub writes: Arc<Mutex<Vec<(PathBuf, String)>>>,
    /// Directories whose `rmdir` answers `EBUSY`, as a cgroup still holding a process.
    pub busy: Arc<Mutex<BTreeSet<PathBuf>>>,
    /// Files whose write answers `EBUSY`.
    pub refuse: Arc<Mutex<BTreeSet<PathBuf>>>,
}

impl Steer {
    /// Every write so far.
    #[must_use]
    pub fn writes(&self) -> Vec<(PathBuf, String)> {
        lock(&self.writes).clone()
    }
}

/// The fake filesystem, steered through its [`Steer`].
#[derive(Debug)]
pub struct TempCgroupFs(pub Steer);

impl CgroupFs for TempCgroupFs {
    fn mkdir(&self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn rmdir(&self, path: &Path) -> io::Result<()> {
        if lock(&self.0.busy).contains(path) {
            return Err(io::Error::from_raw_os_error(Errno::EBUSY as i32));
        }
        fs::remove_dir_all(path)
    }

    fn read(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(&self, path: &Path, text: &str) -> io::Result<()> {
        if lock(&self.0.refuse).contains(path) {
            return Err(io::Error::from_raw_os_error(Errno::EBUSY as i32));
        }
        lock(&self.0.writes).push((path.to_path_buf(), text.to_owned()));
        fs::write(path, text)
    }

    fn open_procs(&self, path: &Path) -> io::Result<File> {
        OpenOptions::new().create(true).append(true).open(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
}

/// A capped tree rooted at `dir/afkd.service`, its default `default`, with `runs/`
/// made: the tree, its `runs/` and its steer.
///
/// # Errors
///
/// Returns the [`io::Error`] of a `runs/` directory that cannot be made.
pub fn capped(dir: &Path, default: Ceiling) -> io::Result<(CgroupTree, PathBuf, Steer)> {
    let root = dir.join("afkd.service");
    let runs = root.join("runs");
    fs::create_dir_all(&runs)?;
    let steer = Steer::default();
    let tree = CgroupTree {
        root,
        runs: runs.clone(),
        default,
        fs: Box::new(TempCgroupFs(steer.clone())),
        next: AtomicU64::new(1),
        lingering: Mutex::new(Vec::new()),
    };
    Ok((tree, runs, steer))
}
