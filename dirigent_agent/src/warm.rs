//! Anthropic's prompt cache keeps a prompt for an hour after the last request that read or
//! wrote it (the request asks for the hour, `proxy::anthropic`); the request after that writes
//! the whole context again, at 20 times or more what a read costs. A read restarts the hour:
//! through CLIProxyAPI with `claude-haiku-5-5` in December 2026, a prompt read at 50 minutes
//! was still cached at 70, and one left alone was not.

use crate::proxy::Request;
use crate::session::Session;
use crate::{Out, context, run};
use dirigent_protocol::transcript::{Api, Body, Usage};
use std::sync::Weak;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Inside the cache's hour, with room for a keep-alive's retries.
const EVERY: Duration = Duration::from_secs(55 * 60);
const AT_MOST: u32 = 8;

pub(crate) async fn keep(session: Weak<Session>, mut requested: watch::Receiver<()>) {
    let mut left = 0;
    loop {
        let cold = async {
            if left == 0 {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(EVERY).await;
        };
        tokio::select! {
            sent = requested.changed() => {
                if sent.is_err() {
                    return;
                }
                left = AT_MOST;
            }
            _ = cold => {
                let Some(session) = session.upgrade() else { return };
                left = if session.rewarm().await { left - 1 } else { 0 };
            }
        }
    }
}

impl Session {
    async fn rewarm(&self) -> bool {
        let (last_request, model, runs) = {
            let state = self.state.lock().unwrap();
            let replies = state.branch.iter().enumerate().rev();
            let last =
                replies.filter_map(|(at, entry)| if let Body::Assistant(reply) = &entry.body { Some((at, reply)) } else { None }).next();
            let Some((at, reply)) = last else { return false };
            (context::window(&state.branch[..at]).to_vec(), reply.model.clone(), state.run.is_some())
        };
        let goes_on = runs || !self.jobs.awaited().is_empty() || self.env.host.children_busy(&self.env.thread_id);
        if !goes_on || self.unloaded.load(Ordering::Relaxed) {
            return false;
        }
        let Ok(asking) = self.asking().await else { return false };
        // A model the thread changed to has no cache of it to read.
        if asking.model.api != Api::Anthropic || asking.model.id != model {
            return false;
        }
        let parts = self.parts(&asking.model, asking.effort.as_deref(), &last_request).await;
        if parts.messages.is_empty() {
            return false;
        }
        let compact_at = asking.server_compacts.then_some(asking.compact_past);
        let request = Request {
            max_output: Some(1),
            message_thread: None,
            ..self.request(&parts, &asking.model, asking.effort.as_deref(), compact_at)
        };
        let cancel = CancellationToken::new();
        let reply = run::with_retries(&cancel, |_, _, _| {}, || async { self.llm.stream(&request, &mut |_| {}, &cancel).await }).await;
        let (thread, usage) = (&self.env.thread_id, reply.message.usage);
        // One that wrote found the cache gone. Where the cache does not last the hour, each
        // would write the whole context again: it is the last.
        let read = reply.message.error.is_none() && usage.cache_read >= usage.cache_write;
        match &reply.message.error {
            Some(error) => tracing::warn!(%thread, "the prompt cache goes cold: {error}"),
            None if read => tracing::info!(%thread, read = usage.cache_read, written = usage.cache_write, "kept the prompt cache warm"),
            None => tracing::warn!(%thread, read = usage.cache_read, written = usage.cache_write, "the prompt cache was cold"),
        }
        if usage != Usage::default() {
            self.emit(Out::Spent { provider: asking.model.owner.clone(), model: asking.model.id.clone(), usage });
        }
        read
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::Failure;
    use crate::session::Prompt;
    use crate::testing::{Does, Script, Step, call, prompt, session_with, text};
    use crate::tool::ToolOutput;
    use dirigent_protocol::Notify;
    use dirigent_protocol::transcript::Notice;
    use serde_json::json;
    use std::sync::Arc;

    fn spent(outs: &[Out]) -> usize {
        outs.iter().filter(|out| matches!(out, Out::Spent { .. })).count()
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_in_a_long_tool_call_reads_its_cache_before_it_goes_cold() {
        let dir = tempfile::tempdir().unwrap();
        let mut steps = vec![Step::Say(vec![call("c1", "hang", json!({}))])];
        steps.extend((0..AT_MOST).map(|_| Step::Say(vec![text("a token")])));
        let script = Script::new(steps);
        let hang = Does("hang", std::future::pending::<ToolOutput>);
        let (host, session) = session_with(dir.path(), script.clone(), vec![Arc::new(hang)]);
        session.prompt(Prompt { tools: Some(vec!["message_threads".into()]), ..prompt("go") }).await.unwrap();
        tokio::time::sleep(EVERY * (AT_MOST + 3)).await;
        let requests = script.requests.lock().unwrap();
        assert_eq!(requests.len() as u32, 1 + AT_MOST, "a request, then as many keep-alives as there may be");
        assert!(requests.iter().all(|request| *request == requests[0]), "each is the request again: {requests:#?}");
        assert_eq!(*script.max_output.lock().unwrap(), [vec![None], vec![Some(1); AT_MOST as usize]].concat());
        let in_thread = script.message_threads.lock().unwrap().clone();
        assert_eq!(in_thread, [vec![true], vec![false; AT_MOST as usize]].concat(), "a keep-alive is no part of the conversation");
        assert_eq!(host.transcript(), ["user: go", "assistant: hang({})"]);
        assert_eq!(spent(&host.outs.lock().unwrap()), AT_MOST as usize);
    }

    #[tokio::test(start_paused = true)]
    async fn a_keep_alive_that_would_not_read_the_cache_is_not_sent_or_is_the_last() {
        let say = || Step::Say(vec![text("a token")]);
        let cases = [
            ("gpt", None, None, 1),
            ("model", Some("another"), Some(say()), 1),
            ("model", None, Some(Step::Fail(Failure::Other, "400")), 2),
            ("model", None, Some(Step::Write(50_000)), 2),
            ("model", None, Some(say()), 3),
        ];
        for (model, changed_to, keep_alive, requests) in cases {
            let dir = tempfile::tempdir().unwrap();
            let steps = [Step::Say(vec![call("c1", "hang", json!({}))])].into_iter().chain(keep_alive).chain([say()]);
            let script = Script::new(steps.collect());
            let hang = Does("hang", std::future::pending::<ToolOutput>);
            let (_, session) = session_with(dir.path(), script.clone(), vec![Arc::new(hang)]);
            session.prompt(Prompt { model: Some(model.into()), ..prompt("go") }).await.unwrap();
            while script.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            if let Some(model) = changed_to {
                session.prompt(Prompt { model: Some(model.into()), ..prompt("once you are done") }).await.unwrap();
            }
            tokio::time::sleep(EVERY * 2 + EVERY / 2).await;
            assert_eq!(script.requests.lock().unwrap().len(), requests, "{model} {changed_to:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_whose_turn_ended_is_kept_warm_while_its_sub_agents_run() {
        let dir = tempfile::tempdir().unwrap();
        let script = Script::new(vec![
            Step::Say(vec![text("they are at it")]),
            Step::Say(vec![text("a token")]),
            Step::Say(vec![text("a token")]),
            Step::Say(vec![text("well done")]),
            Step::Say(vec![text("a token")]),
        ]);
        let (host, session) = session_with(dir.path(), script.clone(), vec![]);
        let children_busy = |busy| host.children_busy.store(busy, Ordering::Relaxed);
        let asked = || script.requests.lock().unwrap().clone();
        children_busy(true);
        session.prompt(prompt("go")).await.unwrap();
        tokio::time::sleep(EVERY * 2 + EVERY / 2).await;
        assert_eq!(asked().len(), 3);
        assert!(asked()[1] == asked()[0] && asked()[2] == asked()[0], "{:#?}", asked());

        children_busy(false);
        tokio::time::sleep(EVERY * 2).await;
        children_busy(true);
        tokio::time::sleep(EVERY * 2).await;
        assert_eq!(asked().len(), 3, "only the user would have sent the next request, so the cache went cold");

        assert!(session.deliver(Notice::Info { text: "one is done".into() }, Notify::Asap));
        tokio::time::sleep(EVERY + EVERY / 2).await;
        assert_eq!(asked().len(), 5);
        assert!(asked()[3].0.contains("one is done") && asked()[4] == asked()[3], "{:#?}", asked());
        assert_eq!(*script.max_output.lock().unwrap(), [None, Some(1), Some(1), None, Some(1)]);
        assert_eq!(host.transcript(), ["user: go", "assistant: they are at it", "notice: one is done", "assistant: well done"]);
        assert_eq!(spent(&host.outs.lock().unwrap()), 3);
    }
}
