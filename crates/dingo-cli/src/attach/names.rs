//! Puts the real names of private sessions into what the daemon says, before any of it is drawn.
//! The daemon itself only knows the pseudonyms.

use dingo_core::private_view::{is_private, Live, View};

use super::*;

pub(crate) struct Names {
    data_dir: PathBuf,
    /// The folders of the private sessions, by run.
    folders: HashMap<String, PathBuf>,
    /// Answers that come in pieces.
    live: HashMap<String, Live>,
}

impl Names {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_path_buf(),
            folders: HashMap::new(),
            live: HashMap::new(),
        }
    }

    /// What to show for `message`. The end of a piece of an answer can come with a later one.
    pub(crate) fn shown(&mut self, message: ServerMessage) -> Vec<ServerMessage> {
        let shown = match message {
            ServerMessage::Snapshot {
                runs,
                active_run_ids,
            } => ServerMessage::Snapshot {
                runs: self.runs(runs),
                active_run_ids,
            },
            ServerMessage::SearchResults { query, runs } => ServerMessage::SearchResults {
                query,
                runs: self.runs(runs),
            },
            ServerMessage::Forked {
                source_run_id,
                new_run,
            } => ServerMessage::Forked {
                source_run_id,
                new_run: self.run(new_run),
            },
            ServerMessage::RunCompleted { run } => {
                let mut out = self.end_of_answer(&run.id);
                let run = self.run(run);
                out.push(ServerMessage::RunCompleted { run });
                return out;
            }
            ServerMessage::Progress { run_id, progress } => return self.progress(run_id, progress),
            ServerMessage::Events {
                run_id,
                events,
                verifications,
            } => match self.view(&run_id) {
                Some(view) => {
                    self.live.remove(&run_id);
                    let events = view.events(events, false, |_| true).into_iter();
                    ServerMessage::Events {
                        run_id,
                        events: events.map(|event| event.on_screen()).collect(),
                        verifications: view.all(verifications).on_screen(),
                    }
                }
                None => ServerMessage::Events {
                    run_id,
                    events,
                    verifications,
                },
            },
            message => {
                let run_id = match &message {
                    ServerMessage::ApprovalRequested { request } => Some(&request.run_id),
                    ServerMessage::Compacted { run_id, .. }
                    | ServerMessage::Rewound { run_id, .. }
                    | ServerMessage::Deleted { run_id, .. }
                    | ServerMessage::Renamed { run_id, .. }
                    | ServerMessage::Todos { run_id, .. }
                    | ServerMessage::Checkpoints { run_id, .. } => Some(run_id),
                    _ => None,
                };
                match run_id.and_then(|run_id| self.view(run_id)) {
                    Some(view) => view.all(message).on_screen(),
                    None => message,
                }
            }
        };
        vec![shown]
    }

    fn view(&self, run_id: &str) -> Option<View> {
        let folder = self.folders.get(run_id)?;
        Some(View::of(&self.data_dir, folder))
    }

    fn note(&mut self, run_id: &str, folder: &Path) {
        if is_private(&self.data_dir, folder) {
            self.folders.insert(run_id.to_owned(), folder.to_path_buf());
        }
    }

    fn runs(&mut self, runs: Vec<RunRecord>) -> Vec<RunRecord> {
        runs.into_iter().map(|run| self.run(run)).collect()
    }

    fn run(&mut self, run: RunRecord) -> RunRecord {
        self.note(&run.id, &run.project_root);
        match self.view(&run.id) {
            Some(view) => view.all(run).on_screen(),
            None => run,
        }
    }

    fn progress(&mut self, run_id: String, progress: RunProgress) -> Vec<ServerMessage> {
        if let RunProgress::RunStarted {
            exec_dir: Some(folder),
            ..
        } = &progress
        {
            self.note(&run_id, folder);
        }
        let Some(view) = self.view(&run_id) else {
            return vec![ServerMessage::Progress { run_id, progress }];
        };
        if let RunProgress::Agent { role, event } = progress {
            let live = self.live.entry(run_id.clone());
            let shown = live.or_insert_with(|| view.live()).next(&role, event);
            let message = |(role, event): (String, dingo_core::private_view::Shown<AgentEvent>)| {
                let event = event.on_screen();
                ServerMessage::Progress {
                    run_id: run_id.clone(),
                    progress: RunProgress::Agent { role, event },
                }
            };
            return shown.into_iter().map(message).collect();
        }
        let mut out = self.end_of_answer(&run_id);
        let progress = view.all(progress).on_screen();
        out.push(ServerMessage::Progress { run_id, progress });
        out
    }

    /// The vault can have changed by the next answer, so that one gets a new view.
    fn end_of_answer(&mut self, run_id: &str) -> Vec<ServerMessage> {
        let last = self.live.remove(run_id).and_then(|mut live| live.finish());
        let message = last.map(|(role, event)| ServerMessage::Progress {
            run_id: run_id.to_owned(),
            progress: RunProgress::Agent {
                role,
                event: event.on_screen(),
            },
        });
        message.into_iter().collect()
    }
}
