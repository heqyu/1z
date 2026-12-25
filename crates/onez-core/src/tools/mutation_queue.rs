//! 按规范路径串行化的写锁队列，防止同一文件（含符号链接别名）的并发写改交错。
//!
//! 每个路径对应一个异步互斥锁；表项带引用计数，最后一位使用者释放后即移除，
//! 因此长时间运行的 daemon 不会积累空闲表项。

use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::error::{FileError, FileErrorCode};

/// 活跃路径队列注册表；每个租约代表一位持有者或等待者。
#[derive(Default)]
pub struct MutationQueueRegistry {
    queues: Mutex<HashMap<String, QueueEntry>>,
}

struct QueueEntry {
    mutex: Arc<AsyncMutex<()>>,
    users: usize,
}

struct QueueLease<'a> {
    registry: &'a MutationQueueRegistry,
    key: &'a str,
    mutex: Arc<AsyncMutex<()>>,
}

impl Drop for QueueLease<'_> {
    fn drop(&mut self) {
        let mut queues = self.registry.entries();
        if let Some(entry) = queues.get_mut(self.key) {
            entry.users -= 1;
            if entry.users == 0 {
                queues.remove(self.key);
            }
        }
    }
}

impl MutationQueueRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn entries(&self) -> MutexGuard<'_, HashMap<String, QueueEntry>> {
        // 此锁只保护表结构，绝不在持锁期间等待 I/O。
        self.queues
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lease<'a>(&'a self, key: &'a str) -> QueueLease<'a> {
        let mut queues = self.entries();
        let mutex = if let Some(entry) = queues.get_mut(key) {
            entry.users += 1;
            entry.mutex.clone()
        } else {
            let mutex = Arc::new(AsyncMutex::new(()));
            queues.insert(
                key.to_owned(),
                QueueEntry {
                    mutex: mutex.clone(),
                    users: 1,
                },
            );
            mutex
        };
        QueueLease {
            registry: self,
            key,
            mutex,
        }
    }

    async fn with_key<F, R>(&self, key: &str, f: F) -> Result<R, FileError>
    where
        F: Future<Output = Result<R, FileError>>,
    {
        let lease = self.lease(key);
        // 先释放按键守卫再释放租约，等待中或执行中被 drop 都能正确回收表项。
        let _guard = lease.mutex.lock().await;
        f.await
    }
}

/// 计算队列键：优先使用规范路径；目标不存在时沿用最近可规范化祖先的规范路径加尾段。
pub fn mutation_queue_key(abs: &Path) -> String {
    let abs_text = abs.to_string_lossy();
    match std::fs::canonicalize(abs) {
        Ok(canonical) => return canonical.to_string_lossy().into_owned(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return abs_text.into_owned(),
    }
    for ancestor in abs.ancestors().skip(1) {
        match std::fs::canonicalize(ancestor) {
            Ok(canonical) => {
                if let Ok(suffix) = abs.strip_prefix(ancestor) {
                    return canonical.join(suffix).to_string_lossy().into_owned();
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => break,
        }
    }
    abs_text.into_owned()
}

/// 在取消令牌保护下按规范路径串行执行一次写改操作。
///
/// 等待锁期间被取消的调用在进入回调后立即得到中止错误；锁始终持有到回调结束再释放。
pub async fn with_mutation_queue<F, R>(
    registry: &MutationQueueRegistry,
    abs: &Path,
    cancel: &CancellationToken,
    f: F,
) -> Result<R, FileError>
where
    F: Future<Output = Result<R, FileError>>,
{
    let key = mutation_queue_key(abs);
    let path = abs.to_string_lossy().into_owned();
    registry
        .with_key(&key, async {
            if cancel.is_cancelled() {
                return Err(FileError::new(FileErrorCode::Aborted, "operation aborted")
                    .with_path(path));
            }
            f.await
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("1z-queue-test-{tag}-{}", crate::util::new_id("t")));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn same_path_tasks_run_strictly_serially() {
        let dir = temp_dir("serial");
        let target = dir.join("note.txt");
        let registry = Arc::new(MutationQueueRegistry::new());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let registry = registry.clone();
            let active = active.clone();
            let peak = peak.clone();
            let target = target.clone();
            let cancel = CancellationToken::new();
            handles.push(tokio::spawn(async move {
                with_mutation_queue(&registry, &target, &cancel, async {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 1);
        assert_eq!(registry.entries().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn missing_destination_keeps_key_when_created() {
        let dir = temp_dir("key");
        let registry = Arc::new(MutationQueueRegistry::new());
        let before = mutation_queue_key(&dir.join("sub/new.txt"));
        let cancel = CancellationToken::new();
        with_mutation_queue(&registry, &dir.join("sub/new.txt"), &cancel, async {
            std::fs::create_dir_all(dir.join("sub")).unwrap();
            std::fs::write(dir.join("sub/new.txt"), "written").unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let after = mutation_queue_key(&dir.join("sub/new.txt"));
        assert_eq!(before, after);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn different_paths_run_concurrently() {
        let dir = temp_dir("parallel");
        let registry = Arc::new(MutationQueueRegistry::new());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for index in 0..4 {
            let registry = registry.clone();
            let active = active.clone();
            let peak = peak.clone();
            let target = dir.join(format!("file-{index}.txt"));
            let cancel = CancellationToken::new();
            handles.push(tokio::spawn(async move {
                with_mutation_queue(&registry, &target, &cancel, async {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                })
                .await
            }));
        }
        for handle in handles {
            handle.await.unwrap().unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) > 1);
        assert_eq!(registry.entries().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn dropped_waiter_and_cancelled_call_leave_no_entries() {
        let dir = temp_dir("drop");
        let target = dir.join("file.txt");
        let registry = Arc::new(MutationQueueRegistry::new());
        let holder_registry = registry.clone();
        let holder_target = target.clone();
        let holder = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            with_mutation_queue(&holder_registry, &holder_target, &cancel, async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok(())
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let waiter_registry = registry.clone();
        let waiter_target = target.clone();
        let waiter = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            with_mutation_queue(&waiter_registry, &waiter_target, &cancel, async { Ok(()) }).await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        waiter.abort();
        let _ = waiter.await;
        holder.await.unwrap().unwrap();

        // 已取消的调用拿到中止错误且不留下表项。
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = with_mutation_queue(&registry, &target, &cancel, async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(err.code, FileErrorCode::Aborted);
        assert_eq!(registry.entries().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }
}
