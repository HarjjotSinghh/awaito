//! Between-turn provider changes. Keep one thread, one event log and a new
//! provider session. Never write the expanded context back as a user prompt.
use super::*;

pub(super) fn context(mut events: Vec<Value>) -> String {
    // Do not transfer tool arguments, tool output, hidden reasoning, subagent
    // traffic or the attachment/citation envelopes on historical prompts.
    events.retain(|e| matches!(e["kind"].as_str(), Some("user" | "text")) && e["parent"].is_null());
    for event in &mut events {
        if let Some(text) = event["text"].as_str() {
            let clean = text
                .split("Attached files (read them with your file tools):")
                .next()
                .unwrap_or_default()
                .split("<assistant_citations>")
                .next()
                .unwrap_or_default();
            if clean.len() != text.len() {
                event["text"] = json!(clean.trim());
            }
        }
    }
    let prefix = fork_preamble(&events, FORK_CONTEXT_CHARS);
    prefix.replacen(FORK_INTRO, "You are continuing the same project in a new provider session. Treat this conversation as historical context. Follow the new message below, verify the workspace before editing, and do not repeat earlier actions.\n\n", 1)
}

impl Engine {
    pub fn switch_provider(
        &self,
        tid: &str,
        from: &str,
        agent: &str,
        text: &str,
        updated: &str,
        args: SendArgs,
    ) -> Result<Record, EngineError> {
        let old = self.thread(tid)?;
        if old.agent != from || old.updated_at != updated || from == agent || text.trim().is_empty()
        {
            return Err(bad_request("Thread changed. Select the provider again."));
        }
        if old.read_only
            || old.parent_thread_id.is_some()
            || old.moved_to.is_some()
            || old.hidden.is_some()
            || old.origin != crate::types::Origin::Awaito
        {
            return Err(bad_request(
                "Only an owned main thread can switch providers.",
            ));
        }
        if old.status.is_busy()
            || old.background_pending
            || old.requests.iter().any(|q| q.state == "open")
        {
            return Err(err(
                ErrorCode::Busy,
                "Finish the current turn and resolve open requests first.",
            ));
        }
        let target = self.adapter_named(agent)?;
        let av = target.available().map_err(adapter_err)?;
        if !av.ok {
            return Err(err(ErrorCode::Unavailable, av.reason));
        }
        let access = self.access(agent, Some(Access::Supervised), None)?;
        let mut next = Record {
            id: old.id.clone(),
            agent: agent.into(),
            title: old.title.clone(),
            project: old.project.clone(),
            created_at: old.created_at.clone(),
            updated_at: iso(wall_now()),
            status: Status::Starting,
            access,
            session: self
                .caps_of(agent)
                .preset_session
                .then(|| uuid::Uuid::new_v4().to_string()),
            turn_started_at: Some(iso(wall_now())),
            request_timeout: old.request_timeout,
            last_user: crate::store::short(text, crate::store::LAST_USER_CHARS, false),
            turns: old.turns,
            cost_usd: old.cost_usd,
            receipts: old.receipts.clone(),
            forked_from: old.forked_from.clone(),
            moved_from: old.moved_from.clone(),
            rehomed: old.rehomed.clone(),
            subagents: old.subagents.clone(),
            extra: old.extra.clone(),
            ..Record::default()
        };
        // Validate model/effort as start parameters (ACP profiles may have
        // a dynamic catalog and no model-switch capability).
        if [&args.model, &args.effort].into_iter().flatten().any(|s| {
            s.is_empty() || s.starts_with('-') || s.len() > 256 || s.chars().any(char::is_control)
        }) {
            return Err(bad_request("Invalid provider model or effort."));
        }
        next.model = args.model;
        next.effort = args.effort;
        if let Some(session) = &old.session {
            let retired = next
                .extra
                .entry("previousSessions")
                .or_insert_with(|| json!([]));
            if let Some(rows) = retired.as_array_mut() {
                rows.push(json!({"agent":from, "session":session}));
            }
        }
        let log = self.0.store.events(tid, None, None).map_err(store_err)?;
        if log.is_empty() {
            return Err(bad_request("Conversation history unavailable."));
        }
        let prompt = format!("{}{text}", context(log));
        let spec = self.spec(&next, &prompt, Map::new());
        let _guard = self.0.ev_mu.guard();
        if lock(&self.0.mu).pending.get(tid).copied().unwrap_or(0) > 0 {
            return Err(err(
                ErrorCode::Busy,
                "The conversation changed during handoff.",
            ));
        }
        // Buffer synchronous callbacks until the new route and user message
        // are durable. A rejected launch leaves the old session resumable.
        let pending = Arc::new(Mutex::new(Some(Vec::<Value>::new())));
        let queue = pending.clone();
        {
            let _store = self.0.store.locked();
            if self.thread(tid)? != old {
                return Err(err(ErrorCode::Busy, "The thread changed during handoff."));
            }
            self.0.store.write(&next).map_err(store_err)?;
        }
        let prior = {
            let mut t = lock(&self.0.mu);
            let prior = t.route.get(tid).copied();
            t.route.insert(tid.into(), prior.unwrap_or(0) + 1);
            prior
        };
        let emit = self.emitter(tid);
        let forward = emit.clone();
        let sink: Emit = Arc::new(move |event| {
            let mut q = lock(&queue);
            if let Some(rows) = q.as_mut() {
                rows.push(event);
            } else {
                drop(q);
                forward(event);
            }
        });
        if let Err(e) = target.start(spec, sink) {
            if let Some(route) = prior {
                lock(&self.0.mu).route.insert(tid.into(), route);
            } else {
                lock(&self.0.mu).route.remove(tid);
            }
            let _store = self.0.store.locked();
            self.0.store.write(&old).map_err(store_err)?;
            return Err(adapter_err(e));
        }
        // Only retire the idle source after the launch succeeded. Its late
        // callbacks are fenced even if closing the process takes longer.
        if let Some(source) = self.adapter(from).filter(|a| a.is_running(tid)) {
            let _ = source.stop(tid, old.session.as_deref());
        }
        {
            let mut t = lock(&self.0.mu);
            t.partial.remove(tid);
            t.loops.remove(tid);
            t.seen.remove(tid);
        }
        self.arm(tid);
        let _ = self.0.store.append(
            tid,
            json!({"kind":"provider_switch","from":from,"agent":agent,"model":next.model}),
        );
        let _ = self.0.store.append(tid, json!({"kind":"user","text":text}));
        let buffered = lock(&pending).take().unwrap_or_default();
        for event in buffered {
            emit(event);
        }
        self.reload(tid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_handoff_contains_only_recent_conversation() {
        let text = context(vec![
            json!({"kind":"user","text":"excluded old prompt"}),
            json!({"kind":"text","text":"字".repeat(FORK_CONTEXT_CHARS)}),
            json!({"kind":"user","text":"new goal\n<assistant_citations>excluded citation"}),
            json!({"kind":"thinking","text":"excluded reasoning"}),
            json!({"kind":"text","text":"excluded subagent","parent":"child"}),
            json!({"kind":"tool","summary":"excluded tool"}),
            json!({"kind":"text","text":"latest decision"}),
        ]);
        assert!(text.contains("new goal") && text.contains("latest decision"));
        assert!(!text.contains("excluded"));
        let long = context(vec![
            json!({"kind":"text","text":"字".repeat(FORK_CONTEXT_CHARS + 1)}),
        ]);
        assert_eq!(long.matches('字').count() + 1, FORK_CONTEXT_CHARS);
    }
}
