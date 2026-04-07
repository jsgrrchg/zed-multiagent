use crate::{DbThread, DbThreadMetadata, ThreadsDatabase};
use agent_client_protocol as acp;
use anyhow::{Result, anyhow};
use gpui::{App, Context, Entity, Global, Task, prelude::*};
use std::collections::{HashMap, HashSet};
use util::path_list::PathList;

struct GlobalThreadStore(Entity<ThreadStore>);

impl Global for GlobalThreadStore {}

/// In-memory cache of thread metadata, kept in sync with the on-disk database.
///
/// Mutations follow an optimistic-update pattern: the cache is updated
/// synchronously so the UI reflects the change immediately, and the database
/// write happens asynchronously. If the write fails, the cache is reloaded
/// from disk to restore consistency.
pub struct ThreadStore {
    threads: HashMap<acp::SessionId, DbThreadMetadata>,
    threads_by_paths: HashMap<PathList, HashSet<acp::SessionId>>,
}

impl ThreadStore {
    pub fn init_global(cx: &mut App) {
        let thread_store = cx.new(|cx| Self::new(cx));
        cx.set_global(GlobalThreadStore(thread_store));
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalThreadStore>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalThreadStore>().map(|g| g.0.clone())
    }

    pub fn new(cx: &mut Context<Self>) -> Self {
        let this = Self {
            threads: HashMap::default(),
            threads_by_paths: HashMap::default(),
        };
        this.reload(cx);
        this
    }

    pub fn thread_from_session_id(&self, session_id: &acp::SessionId) -> Option<&DbThreadMetadata> {
        self.threads.get(session_id)
    }

    pub fn load_thread(
        &mut self,
        id: acp::SessionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<DbThread>>> {
        let database_future = ThreadsDatabase::connect(cx);
        cx.background_spawn(async move {
            let database = database_future.await.map_err(|err| anyhow!(err))?;
            database.load_thread(id).await
        })
    }

    pub fn save_thread(
        &mut self,
        id: acp::SessionId,
        thread: crate::DbThread,
        folder_paths: PathList,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let metadata = self.metadata_for_thread(&id, &thread, &folder_paths);
        self.upsert_cached_thread(metadata, cx);

        let database_future = ThreadsDatabase::connect(cx);
        cx.spawn(async move |this, cx| {
            let database = database_future.await.map_err(|err| anyhow!(err))?;
            let result = database.save_thread(id, thread, folder_paths).await;

            if result.is_err() {
                let _ = this.update(cx, |this, cx| this.reload(cx));
            }

            result
        })
    }

    pub fn delete_thread(
        &mut self,
        id: acp::SessionId,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.remove_cached_thread(&id, cx);

        let database_future = ThreadsDatabase::connect(cx);
        cx.spawn(async move |this, cx| {
            let database = database_future.await.map_err(|err| anyhow!(err))?;
            let result = database.delete_thread(id.clone()).await;

            if result.is_err() {
                let _ = this.update(cx, |this, cx| this.reload(cx));
            }

            result
        })
    }

    pub fn delete_threads(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.threads.clear();
        self.threads_by_paths.clear();
        cx.notify();

        let database_future = ThreadsDatabase::connect(cx);
        cx.spawn(async move |this, cx| {
            let database = database_future.await.map_err(|err| anyhow!(err))?;
            let result = database.delete_threads().await;

            if result.is_err() {
                let _ = this.update(cx, |this, cx| this.reload(cx));
            }

            result
        })
    }

    pub fn reload(&self, cx: &mut Context<Self>) {
        let database_connection = ThreadsDatabase::connect(cx);
        cx.spawn(async move |this, cx| {
            let database = database_connection.await.map_err(|err| anyhow!(err))?;
            let all_threads = database.list_threads().await?;
            this.update(cx, |this, cx| {
                this.replace_cache(all_threads, cx);
            })
        })
        .detach_and_log_err(cx);
    }

    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = DbThreadMetadata> + '_ {
        self.sorted_entries().into_iter()
    }

    /// Returns threads whose folder_paths match the given paths exactly.
    /// Uses a cached index for O(1) lookup per path list.
    pub fn threads_for_paths(&self, paths: &PathList) -> impl Iterator<Item = &DbThreadMetadata> {
        self.threads_by_paths
            .get(paths)
            .into_iter()
            .flat_map(|session_ids| session_ids.iter().filter_map(|id| self.threads.get(id)))
    }

    fn metadata_for_thread(
        &self,
        id: &acp::SessionId,
        thread: &DbThread,
        folder_paths: &PathList,
    ) -> DbThreadMetadata {
        let existing_thread = self.threads.get(id);
        let parent_session_id = thread
            .subagent_context
            .as_ref()
            .map(|ctx| ctx.parent_thread_id.clone());

        DbThreadMetadata {
            id: id.clone(),
            parent_session_id,
            title: thread.title.clone(),
            updated_at: thread.updated_at,
            created_at: existing_thread
                .and_then(|thread| thread.created_at)
                .or(Some(thread.updated_at)),
            folder_paths: folder_paths.clone(),
        }
    }

    fn replace_cache(&mut self, all_threads: Vec<DbThreadMetadata>, cx: &mut Context<Self>) {
        self.threads.clear();
        self.threads_by_paths.clear();

        for thread in all_threads {
            self.upsert_cached_thread(thread, cx);
        }
    }

    fn upsert_cached_thread(&mut self, thread: DbThreadMetadata, cx: &mut Context<Self>) {
        if thread.parent_session_id.is_some() {
            self.remove_cached_thread(&thread.id, cx);
            return;
        }

        let previous_paths = self.threads.get(&thread.id).and_then(|previous_thread| {
            (previous_thread.folder_paths != thread.folder_paths)
                .then(|| previous_thread.folder_paths.clone())
        });

        if let Some(previous_paths) = previous_paths {
            self.remove_thread_from_path_index(&previous_paths, &thread.id);
        }

        self.threads.insert(thread.id.clone(), thread.clone());
        self.threads_by_paths
            .entry(thread.folder_paths.clone())
            .or_default()
            .insert(thread.id);
        cx.notify();
    }

    fn remove_cached_thread(&mut self, session_id: &acp::SessionId, cx: &mut Context<Self>) {
        if let Some(previous_thread) = self.threads.remove(session_id) {
            self.remove_thread_from_path_index(&previous_thread.folder_paths, session_id);
            cx.notify();
        }
    }

    fn remove_thread_from_path_index(&mut self, paths: &PathList, session_id: &acp::SessionId) {
        let mut should_remove = false;
        if let Some(session_ids) = self.threads_by_paths.get_mut(paths) {
            session_ids.remove(session_id);
            should_remove = session_ids.is_empty();
        }
        if should_remove {
            self.threads_by_paths.remove(paths);
        }
    }

    fn sorted_entries(&self) -> Vec<DbThreadMetadata> {
        let mut entries = self.threads.values().cloned().collect::<Vec<_>>();
        entries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};
    use collections::HashMap;
    use gpui::TestAppContext;
    use std::sync::Arc;

    fn session_id(value: &str) -> acp::SessionId {
        acp::SessionId::new(Arc::<str>::from(value))
    }

    fn make_thread(title: &str, updated_at: DateTime<Utc>) -> DbThread {
        DbThread {
            title: title.to_string().into(),
            messages: Vec::new(),
            updated_at,
            detailed_summary: None,
            initial_project_snapshot: None,
            cumulative_token_usage: Default::default(),
            request_token_usage: HashMap::default(),
            model: None,
            profile: None,
            imported: false,
            subagent_context: None,
            speed: None,
            thinking_enabled: false,
            thinking_effort: None,
            draft_prompt: None,
            ui_scroll_position: None,
        }
    }

    #[gpui::test]
    async fn test_entries_are_sorted_by_updated_at(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let older_id = session_id("thread-a");
        let newer_id = session_id("thread-b");

        let older_thread = make_thread(
            "Thread A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        let newer_thread = make_thread(
            "Thread B",
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
        );

        let save_older = thread_store.update(cx, |store, cx| {
            store.save_thread(older_id.clone(), older_thread, PathList::default(), cx)
        });
        save_older.await.unwrap();

        let save_newer = thread_store.update(cx, |store, cx| {
            store.save_thread(newer_id.clone(), newer_thread, PathList::default(), cx)
        });
        save_newer.await.unwrap();

        cx.run_until_parked();

        let entries: Vec<_> = thread_store.read_with(cx, |store, _cx| store.entries().collect());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, newer_id);
        assert_eq!(entries[1].id, older_id);
    }

    #[gpui::test]
    async fn test_delete_threads_clears_entries(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let thread_id = session_id("thread-a");
        let thread = make_thread(
            "Thread A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );

        let save_task = thread_store.update(cx, |store, cx| {
            store.save_thread(thread_id, thread, PathList::default(), cx)
        });
        save_task.await.unwrap();

        cx.run_until_parked();
        assert!(!thread_store.read_with(cx, |store, _cx| store.is_empty()));

        let delete_task = thread_store.update(cx, |store, cx| store.delete_threads(cx));
        delete_task.await.unwrap();
        cx.run_until_parked();

        assert!(thread_store.read_with(cx, |store, _cx| store.is_empty()));
    }

    #[gpui::test]
    async fn test_delete_thread_removes_only_target(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let first_id = session_id("thread-a");
        let second_id = session_id("thread-b");

        let first_thread = make_thread(
            "Thread A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        let second_thread = make_thread(
            "Thread B",
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
        );

        let save_first = thread_store.update(cx, |store, cx| {
            store.save_thread(first_id.clone(), first_thread, PathList::default(), cx)
        });
        save_first.await.unwrap();
        let save_second = thread_store.update(cx, |store, cx| {
            store.save_thread(second_id.clone(), second_thread, PathList::default(), cx)
        });
        save_second.await.unwrap();
        cx.run_until_parked();

        let delete_task =
            thread_store.update(cx, |store, cx| store.delete_thread(first_id.clone(), cx));
        delete_task.await.unwrap();
        cx.run_until_parked();

        let entries: Vec<_> = thread_store.read_with(cx, |store, _cx| store.entries().collect());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, second_id);
    }

    #[gpui::test]
    async fn test_save_thread_refreshes_ordering(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let first_id = session_id("thread-a");
        let second_id = session_id("thread-b");

        let first_thread = make_thread(
            "Thread A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        let second_thread = make_thread(
            "Thread B",
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
        );

        let save_first = thread_store.update(cx, |store, cx| {
            store.save_thread(first_id.clone(), first_thread, PathList::default(), cx)
        });
        save_first.await.unwrap();
        let save_second = thread_store.update(cx, |store, cx| {
            store.save_thread(second_id.clone(), second_thread, PathList::default(), cx)
        });
        save_second.await.unwrap();
        cx.run_until_parked();

        let updated_first = make_thread(
            "Thread A",
            Utc.with_ymd_and_hms(2024, 1, 3, 0, 0, 0).unwrap(),
        );
        let update_task = thread_store.update(cx, |store, cx| {
            store.save_thread(first_id.clone(), updated_first, PathList::default(), cx)
        });
        update_task.await.unwrap();
        cx.run_until_parked();

        let entries: Vec<_> = thread_store.read_with(cx, |store, _cx| store.entries().collect());
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, first_id);
        assert_eq!(entries[1].id, second_id);
    }

    #[gpui::test]
    async fn test_threads_for_paths_filters_correctly(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let project_a_paths = PathList::new(&[std::path::PathBuf::from("/home/user/project-a")]);
        let project_b_paths = PathList::new(&[std::path::PathBuf::from("/home/user/project-b")]);

        let thread_a = make_thread(
            "Thread in A",
            Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
        );
        let thread_b = make_thread(
            "Thread in B",
            Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
        );
        let thread_a_id = session_id("thread-a");
        let thread_b_id = session_id("thread-b");

        let save_a = thread_store.update(cx, |store, cx| {
            store.save_thread(thread_a_id.clone(), thread_a, project_a_paths.clone(), cx)
        });
        save_a.await.unwrap();

        let save_b = thread_store.update(cx, |store, cx| {
            store.save_thread(thread_b_id.clone(), thread_b, project_b_paths.clone(), cx)
        });
        save_b.await.unwrap();

        cx.run_until_parked();

        thread_store.read_with(cx, |store, _cx| {
            let a_threads: Vec<_> = store.threads_for_paths(&project_a_paths).collect();
            assert_eq!(a_threads.len(), 1);
            assert_eq!(a_threads[0].id, thread_a_id);

            let b_threads: Vec<_> = store.threads_for_paths(&project_b_paths).collect();
            assert_eq!(b_threads.len(), 1);
            assert_eq!(b_threads[0].id, thread_b_id);

            let nonexistent = PathList::new(&[std::path::PathBuf::from("/nonexistent")]);
            let no_threads: Vec<_> = store.threads_for_paths(&nonexistent).collect();
            assert!(no_threads.is_empty());
        });
    }

    #[gpui::test]
    async fn test_save_thread_updates_cache_before_db_round_trip(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let thread_id = session_id("thread-a");
        let paths = PathList::new(&[std::path::PathBuf::from("/home/user/project-a")]);
        let thread = make_thread(
            "Immediate Thread",
            Utc.with_ymd_and_hms(2024, 1, 3, 0, 0, 0).unwrap(),
        );

        let save_task = thread_store.update(cx, |store, cx| {
            let save_task = store.save_thread(thread_id.clone(), thread, paths.clone(), cx);

            let entries = store.entries().collect::<Vec<_>>();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].id, thread_id);

            let path_entries = store.threads_for_paths(&paths).collect::<Vec<_>>();
            assert_eq!(path_entries.len(), 1);
            assert_eq!(path_entries[0].id, thread_id);

            save_task
        });

        save_task.await.unwrap();
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_save_thread_moves_cached_path_index_without_reload(cx: &mut TestAppContext) {
        let thread_store = cx.new(|cx| ThreadStore::new(cx));
        cx.run_until_parked();

        let thread_id = session_id("thread-a");
        let old_paths = PathList::new(&[std::path::PathBuf::from("/home/user/project-a")]);
        let new_paths = PathList::new(&[std::path::PathBuf::from("/home/user/project-b")]);

        let save_original = thread_store.update(cx, |store, cx| {
            store.save_thread(
                thread_id.clone(),
                make_thread(
                    "Thread A",
                    Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap(),
                ),
                old_paths.clone(),
                cx,
            )
        });
        save_original.await.unwrap();

        let save_moved = thread_store.update(cx, |store, cx| {
            let save_task = store.save_thread(
                thread_id.clone(),
                make_thread(
                    "Thread A",
                    Utc.with_ymd_and_hms(2024, 1, 2, 0, 0, 0).unwrap(),
                ),
                new_paths.clone(),
                cx,
            );

            assert!(
                store
                    .threads_for_paths(&old_paths)
                    .collect::<Vec<_>>()
                    .is_empty()
            );
            let new_entries = store.threads_for_paths(&new_paths).collect::<Vec<_>>();
            assert_eq!(new_entries.len(), 1);
            assert_eq!(new_entries[0].id, thread_id);

            save_task
        });
        save_moved.await.unwrap();
        cx.run_until_parked();
    }
}
