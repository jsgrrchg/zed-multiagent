use collections::{HashMap, HashSet, vecmap::VecMap};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{App, Entity, SharedString};
use util::path_list::PathList;
use workspace::{MultiWorkspace, Workspace};

/// Identifies a project group by a canonicalized set of workspace root paths.
#[derive(PartialEq, Eq, Hash, Clone)]
pub struct ProjectGroupName {
    path_list: PathList,
}

impl ProjectGroupName {
    pub fn display_name(&self) -> SharedString {
        let mut names = Vec::with_capacity(self.path_list.paths().len());
        for abs_path in self.path_list.paths() {
            if let Some(name) = abs_path.file_name() {
                names.push(name.to_string_lossy().to_string());
            }
        }

        if names.is_empty() {
            "Empty Workspace".into()
        } else {
            names.join(", ").into()
        }
    }

    pub fn path_list(&self) -> &PathList {
        &self.path_list
    }
}

#[derive(Default)]
pub struct ProjectGroup {
    pub workspaces: Vec<Entity<Workspace>>,
    covered_paths: HashSet<Arc<Path>>,
}

impl ProjectGroup {
    fn add_workspace(&mut self, workspace: &Entity<Workspace>, cx: &App) {
        if !self.workspaces.contains(workspace) {
            self.workspaces.push(workspace.clone());
        }

        for path in workspace.read(cx).root_paths(cx) {
            self.covered_paths.insert(path);
        }
    }

    pub fn first_workspace(&self) -> &Entity<Workspace> {
        self.workspaces
            .first()
            .expect("groups always have at least one workspace")
    }
}

pub struct ProjectGroupBuilder {
    directory_mappings: HashMap<PathBuf, PathBuf>,
    project_groups: VecMap<ProjectGroupName, ProjectGroup>,
}

impl ProjectGroupBuilder {
    fn new() -> Self {
        Self {
            directory_mappings: HashMap::default(),
            project_groups: VecMap::new(),
        }
    }

    pub fn from_multiworkspace(multi_workspace: &MultiWorkspace, cx: &App) -> Self {
        let mut builder = Self::new();

        for workspace in multi_workspace.workspaces() {
            builder.add_workspace_mappings(workspace.read(cx), cx);
        }

        for workspace in multi_workspace.workspaces() {
            let group_name = builder.canonical_workspace_paths(workspace, cx);
            builder
                .project_group_entry(&group_name)
                .add_workspace(workspace, cx);
        }

        builder
    }

    fn project_group_entry(&mut self, name: &ProjectGroupName) -> &mut ProjectGroup {
        self.project_groups.entry_ref(name).or_insert_default()
    }

    fn add_mapping(&mut self, work_directory: &Path, original_repo: &Path) {
        let old = self
            .directory_mappings
            .insert(work_directory.to_path_buf(), original_repo.to_path_buf());
        if let Some(old) = old {
            debug_assert_eq!(
                old.as_path(),
                original_repo,
                "all worktrees should map to the same main worktree"
            );
        }
    }

    pub fn add_workspace_mappings(&mut self, workspace: &Workspace, cx: &App) {
        for repo in workspace.project().read(cx).repositories(cx).values() {
            let snapshot = repo.read(cx).snapshot();

            self.add_mapping(
                &snapshot.work_directory_abs_path,
                &snapshot.original_repo_abs_path,
            );

            for worktree in snapshot.linked_worktrees.iter() {
                self.add_mapping(&worktree.path, &snapshot.original_repo_abs_path);
            }
        }
    }

    fn canonical_workspace_paths(
        &self,
        workspace: &Entity<Workspace>,
        cx: &App,
    ) -> ProjectGroupName {
        let root_paths = workspace.read(cx).root_paths(cx);
        let paths: Vec<_> = root_paths
            .iter()
            .map(|path| self.canonicalize_path(path).to_path_buf())
            .collect();
        ProjectGroupName {
            path_list: PathList::new(&paths),
        }
    }

    pub fn canonicalize_path<'a>(&'a self, path: &'a Path) -> &'a Path {
        self.directory_mappings
            .get(path)
            .map(AsRef::as_ref)
            .unwrap_or(path)
    }

    pub fn group_owns_worktree(
        &self,
        group: &ProjectGroup,
        group_path_list: &PathList,
        worktree_path: &Path,
    ) -> bool {
        if group.covered_paths.contains(worktree_path) {
            return false;
        }

        let canonical = self.canonicalize_path_list(&PathList::new(&[worktree_path]));
        canonical == *group_path_list
    }

    fn canonicalize_path_list(&self, path_list: &PathList) -> PathList {
        let paths: Vec<_> = path_list
            .paths()
            .iter()
            .map(|path| self.canonicalize_path(path).to_path_buf())
            .collect();
        PathList::new(&paths)
    }

    pub fn groups(&self) -> impl Iterator<Item = (&ProjectGroupName, &ProjectGroup)> {
        self.project_groups.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use settings::SettingsStore;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme::init(theme::LoadThemes::JustBase, cx);
        });
    }

    async fn create_fs_with_main_and_worktree(cx: &mut TestAppContext) -> Arc<FakeFs> {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/project",
            serde_json::json!({
                ".git": {
                    "worktrees": {
                        "feature-a": {
                            "commondir": "../../",
                            "HEAD": "ref: refs/heads/feature-a",
                        },
                    },
                },
                "src": {},
            }),
        )
        .await;
        fs.insert_tree(
            "/wt/feature-a",
            serde_json::json!({
                ".git": "gitdir: /project/.git/worktrees/feature-a",
                "src": {},
            }),
        )
        .await;
        fs.with_git_state(std::path::Path::new("/project/.git"), false, |state| {
            state.worktrees.push(git::repository::Worktree {
                path: std::path::PathBuf::from("/wt/feature-a"),
                ref_name: "refs/heads/feature-a".into(),
                sha: "abc".into(),
                is_main: false,
            });
        })
        .expect("git state should be set");
        fs
    }

    #[gpui::test]
    async fn test_main_repo_maps_to_itself(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = create_fs_with_main_and_worktree(cx).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let project = project::Project::test(fs.clone(), ["/project".as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        multi_workspace.read_with(cx, |multi_workspace, cx| {
            let mut canonicalizer = ProjectGroupBuilder::new();
            for workspace in multi_workspace.workspaces() {
                canonicalizer.add_workspace_mappings(workspace.read(cx), cx);
            }

            assert_eq!(
                canonicalizer.canonicalize_path(Path::new("/project")),
                Path::new("/project"),
            );
            assert_eq!(
                canonicalizer.canonicalize_path(Path::new("/something/else")),
                Path::new("/something/else"),
            );
        });
    }

    #[gpui::test]
    async fn test_worktree_checkout_canonicalizes_to_main_repo(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = create_fs_with_main_and_worktree(cx).await;
        cx.update(|cx| <dyn fs::Fs>::set_global(fs.clone(), cx));

        let project = project::Project::test(fs.clone(), ["/wt/feature-a".as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        multi_workspace.read_with(cx, |multi_workspace, cx| {
            let mut canonicalizer = ProjectGroupBuilder::new();
            for workspace in multi_workspace.workspaces() {
                canonicalizer.add_workspace_mappings(workspace.read(cx), cx);
            }

            assert_eq!(
                canonicalizer.canonicalize_path(Path::new("/wt/feature-a")),
                Path::new("/project"),
            );
        });
    }
}
