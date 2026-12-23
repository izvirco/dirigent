use crate::Service;
use dirigent_protocol::Notify;
use dirigent_protocol::transcript::Notice;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info};

const MAX_RESUMES: u32 = 3;
const FORGET_RESUMES_AFTER: Duration = Duration::from_secs(60 * 60);
const PROXY_RETRY: Duration = Duration::from_secs(5);

impl Service {
    pub(crate) fn store_working(&self, thread_id: &str) {
        let working = self.live.running_since(thread_id).is_some() || self.live.jobs(thread_id).waited_on > 0;
        if let Err(e) = self.storage.lock().unwrap().set_working(thread_id, working) {
            error!(thread = %thread_id, "store that it works: {e:#}");
        }
    }

    pub(crate) fn resume_cut_off(self: &Arc<Self>, cut_off: Vec<String>) {
        if cut_off.is_empty() {
            return;
        }
        info!("{} threads were cut off at work: resuming them once the proxy answers", cut_off.len());
        cut_off.iter().for_each(|thread_id| self.live.begin_run(thread_id));
        let this = self.clone();
        tokio::spawn(async move {
            while this.models.refresh().await.map_or(true, |models| models.is_empty()) {
                tokio::time::sleep(PROXY_RETRY).await;
            }
            let resumed = cut_off.iter().map(|thread_id| this.resume(thread_id, "Dirigent stopped while this thread worked."));
            futures_util::future::join_all(resumed).await;
            tokio::time::sleep(FORGET_RESUMES_AFTER).await;
            if let Err(e) = this.storage.lock().unwrap().forget_resumes() {
                error!("forget the resumes: {e:#}");
            }
        });
    }

    pub(crate) async fn revive(self: Arc<Self>, thread_id: String, bug: String) {
        error!(thread = %thread_id, "the run hit a bug: {bug}");
        self.screens.clear(&thread_id);
        self.agent.unload(&thread_id);
        self.live.unloaded(&thread_id);
        self.resume(&thread_id, &format!("This run hit a bug in Dirigent: {bug}.")).await;
    }

    async fn resume(&self, thread_id: &str, why: &str) {
        if let Err(e) = self.try_resume(thread_id, why).await {
            error!(thread = %thread_id, "resume: {e:#}");
            self.live.settle(thread_id);
            self.store_working(thread_id);
        }
        self.push_threads_soon();
    }

    async fn try_resume(&self, thread_id: &str, why: &str) -> anyhow::Result<()> {
        let Some(resumes) = self.storage.lock().unwrap().count_resume(thread_id)? else { return Ok(()) };
        let session = self.ensure_loaded(thread_id).await?;
        let stopped_or_prompted_meanwhile = self.live.running_since(thread_id).is_none() || session.running();
        if stopped_or_prompted_meanwhile {
            return Ok(());
        }
        info!(thread = %thread_id, resumes, "resuming");
        if resumes > MAX_RESUMES {
            session.end_dead_run(&format!("{why} It was resumed {MAX_RESUMES} times already, so it stays stopped."));
            return Ok(());
        }
        let text = format!(
            "{why} You have been started again: go on from where you were.\n\
             - Everything you had running (commands, background jobs, servers, apps on your screen) is cut off from you. Some of it \
             may still run: look before you start it again.\n\
             - A tool call without a result may have done part of its work.\n\
             - A message on its way to you may be lost. If you have sub-agents, ask for their `status`."
        );
        session.notify(Notice::Info { text }, Notify::Asap)
    }
}
