//! A turn of Claude's: what the program says of it becomes facts of the thread.

use tokio::sync::oneshot;
use tokio::time::Instant;

use super::super::finish::End;
use super::super::session::timed;
use super::super::streaming::Filter;
use super::tools::{self, Call, Output, Streamed};
use super::usage::{self, Ledger};
use super::*;
use crate::providers::claude::DRIVER;
use crate::providers::claude::catalog::Catalog;

const TEXT: &str = "assistant_message";
const THOUGHT: &str = "reasoning";
/// What stands between a stopped turn and the message it was asked with.
const STOPPED_PROMPT: &str = ":prompt:";

pub fn reference(native: &str, strength: &str) -> Value {
    json!({ "driver": DRIVER, "nativeId": native, "strength": strength })
}

/// A piece of text Claude is writing.
struct Text {
    kind: &'static str,
    native: String,
    text: String,
    since: String,
}

/// A part of the message that is being written.
enum Block {
    Text(Text),
    Tool {
        id: String,
        input: String,
        is_done: bool,
    },
}

/// The message that is being written, block by block.
struct Stream {
    id: String,
    usage: Value,
    blocks: BTreeMap<u64, Block>,
    counts: [usize; 2],
    /// The texts that are finished, in the order of the whole message.
    written: [Vec<Text>; 2],
}

struct Tool {
    call: Call,
    node: Value,
    /// Whether its input is still being written.
    is_streamed: bool,
}

struct Planned {
    native: String,
    plan: Value,
    about: Value,
}

/// A question that waits for the user.
pub struct Asked {
    /// The name of the program's call.
    pub call: String,
    pub request: Value,
    pub facts: Vec<(&'static str, Value)>,
}

/// A message that came into the turn.
pub struct Steer {
    pub uuid: String,
    pub item: Value,
    pub is_read: bool,
}

/// What a turn has to know of the conversation it is in.
pub struct Scene<'a> {
    pub catalog: &'a Catalog,
    pub compact_at: Option<u64>,
}

/// What follows from a message.
pub enum Said {
    Facts(Vec<Fact>),
    /// The turn is over.
    End(Vec<Fact>, Box<End>),
}

pub struct Turn {
    pub run: Value,
    pub id: String,
    pub native: String,
    pub filter: Filter,
    pub prompt: String,
    pub stop_by: Option<Instant>,
    /// Held by whoever waits for the end of the turn.
    pub over: Option<oneshot::Sender<()>>,
    pub asked: HashMap<String, Asked>,
    pub steers: Vec<Steer>,
    /// Messages the turn ended without reading.
    pub unread: Vec<Value>,
    /// What the models had used before the turn, when that is known.
    pub before: Option<Ledger>,
    pub now: Option<Ledger>,
    pub window: Option<u64>,
    /// The turn as it is, and as it was last told.
    doc: Value,
    told: Value,
    has_begun: bool,
    stream: Option<Stream>,
    /// Texts whose message broke off before it was whole.
    abandoned: Vec<Text>,
    has_said: bool,
    counts: HashMap<String, [usize; 2]>,
    seen: HashSet<String>,
    tools: HashMap<String, Tool>,
    plans: Vec<Planned>,
    tasks: Vec<Value>,
    compaction: Option<Value>,
    retry: Option<Value>,
    blocked: Vec<(String, String)>,
    models: Vec<String>,
    earlier: Vec<Value>,
    has_subagents: bool,
}

impl Turn {
    pub fn new(run: Value, doc: Value, prompt: String, filter: Filter) -> Self {
        Self {
            run,
            id: thread::text(&doc["id"]).to_owned(),
            native: thread::text(&doc["nativeTurnRef"]["nativeId"]).to_owned(),
            filter,
            prompt,
            stop_by: None,
            over: None,
            asked: HashMap::new(),
            steers: Vec::new(),
            unread: Vec::new(),
            before: None,
            now: None,
            window: None,
            told: doc.clone(),
            doc,
            has_begun: false,
            stream: None,
            abandoned: Vec::new(),
            has_said: false,
            counts: HashMap::new(),
            seen: HashSet::new(),
            tools: HashMap::new(),
            plans: Vec::new(),
            tasks: Vec::new(),
            compaction: None,
            retry: None,
            blocked: Vec::new(),
            models: Vec::new(),
            earlier: Vec::new(),
            has_subagents: false,
        }
    }

    fn is_stopping(&self) -> bool {
        self.stop_by.is_some()
    }

    fn fact(&self, kind: &'static str, node: &Value, payload: Value, at: &str) -> Fact {
        let thread = thread::text(&self.run["threadId"]);
        fact(
            kind,
            thread,
            about_node(DRIVER, &self.run, node),
            payload,
            at,
        )
    }

    /// The node of a turn itself, for what has none of its own.
    fn root(&self, native: Value, at: &str) -> Value {
        json!({
            "id": self.run["rootNodeId"], "nativeItemRef": native, "startedAt": at,
            "completedAt": null,
        })
    }

    fn item(&self, id: &str, node: &Value, status: &str, at: &str, fields: Value) -> Value {
        with(&item_of(&self.run, &self.id, id, node, status, at), fields)
    }

    // ---- The turn itself

    fn tell(&mut self, at: &str) -> Vec<Fact> {
        if self.doc == self.told {
            return Vec::new();
        }
        self.told = self.doc.clone();
        vec![self.fact(
            "provider-turn.updated",
            &self.run["rootNodeId"],
            self.doc.clone(),
            at,
        )]
    }

    fn use_up(&mut self, used: &Value, scene: &Scene, at: &str) {
        if usage::input_of(used) == 0 {
            return;
        }
        let told = usage::of_message(used, self.window, scene.compact_at, at);
        self.doc["tokenUsage"] = told;
    }

    // ---- Texts

    fn write(&self, text: &Text, status: &str, at: &str) -> Vec<Fact> {
        let id = |prefix: &str| ids::of_item(prefix, DRIVER, &text.native);
        let native = reference(&text.native, "strong");
        let is_open = status == "running";
        let ended = if is_open { Value::Null } else { at.into() };
        let mut fields = json!({ "type": text.kind, "text": text.text, "streaming": is_open });
        if text.kind == THOUGHT {
            let node = with(
                &self.root(native, &text.since),
                json!({ "completedAt": ended }),
            );
            fields["title"] = "Thinking".into();
            let item = self.item(&id("turn-item"), &node, status, at, fields);
            return vec![self.fact("turn-item.updated", &node["id"], item, at)];
        }
        let node = node_of(
            &self.run,
            &self.id,
            &id("node"),
            text.kind,
            native,
            &text.since,
        );
        let node = with(&node, json!({ "status": status, "completedAt": ended }));
        fields["messageId"] = id("message").into();
        let message = json!({
            "createdBy": "agent",
            "creationSource": "provider",
            "id": id("message"),
            "threadId": self.run["threadId"],
            "runId": self.run["id"],
            "nodeId": node["id"],
            "role": "assistant",
            "text": text.text,
            "attachments": [],
            "streaming": is_open,
            "createdAt": text.since,
            "updatedAt": at,
        });
        let item = self.item(&id("turn-item"), &node, status, at, fields);
        let (about, mut facts) = (node["id"].clone(), Vec::new());
        facts.push(self.fact("node.updated", &about, node, at));
        facts.push(self.fact("message.updated", &about, message, at));
        facts.push(self.fact("turn-item.updated", &about, item, at));
        facts
    }

    /// Takes back what a message said that Claude then began anew.
    fn withdraw(&mut self, at: &str) -> Vec<Fact> {
        let mut facts = Vec::new();
        for mut text in std::mem::take(&mut self.abandoned) {
            text.text.clear();
            facts.extend(self.write(&text, "cancelled", at));
        }
        facts
    }

    fn open_block(&mut self, index: u64, block: &Value, at: &str) -> Vec<Fact> {
        let Some(stream) = &mut self.stream else {
            return Vec::new();
        };
        let kind = thread::text(&block["type"]);
        let text = match kind {
            "text" => Some((0, TEXT, "text")),
            "thinking" => Some((1, THOUGHT, "thinking")),
            _ => None,
        };
        if let Some((place, kind, name)) = text {
            let native = format!("{}:{name}:{}", stream.id, stream.counts[place]);
            stream.counts[place] += 1;
            let text = Text {
                kind,
                native,
                text: String::new(),
                since: at.to_owned(),
            };
            stream.blocks.insert(index, Block::Text(text));
            return match block[name].as_str() {
                Some(piece) if !piece.is_empty() => self.add_text(index, piece, at),
                _ => Vec::new(),
            };
        }
        let (id, name) = (thread::text(&block["id"]), thread::text(&block["name"]));
        let is_tool = matches!(kind, "tool_use" | "server_tool_use" | "mcp_tool_use");
        if !is_tool || name == "TodoWrite" {
            return Vec::new();
        }
        let call = Block::Tool {
            id: id.to_owned(),
            input: String::new(),
            is_done: false,
        };
        stream.blocks.insert(index, call);
        self.start_tool(id, name, block["input"].clone(), &Value::Null, true, at)
    }

    fn add_text(&mut self, index: u64, piece: &str, at: &str) -> Vec<Fact> {
        let mut facts = Vec::new();
        if !self.abandoned.is_empty() && !js_trim(piece).is_empty() {
            facts.extend(self.withdraw(at));
        }
        let Some(stream) = &mut self.stream else {
            return facts;
        };
        let Some(Block::Text(mut text)) = stream.blocks.remove(&index) else {
            return facts;
        };
        text.text.push_str(piece);
        // What is only blank so far may stay so.
        if !js_trim(&text.text).is_empty() {
            self.has_said |= text.kind == TEXT;
            facts.extend(self.write(&text, "running", at));
        }
        if let Some(stream) = &mut self.stream {
            stream.blocks.insert(index, Block::Text(text));
        }
        facts
    }

    fn add_input(&mut self, index: u64, piece: &str, at: &str) -> Vec<Fact> {
        let Some(Block::Tool { id, input, is_done }) =
            (self.stream.as_mut()).and_then(|stream| stream.blocks.get_mut(&index))
        else {
            return Vec::new();
        };
        if *is_done {
            return Vec::new();
        }
        input.push_str(piece);
        match tools::streamed(input, piece) {
            Streamed::Unfinished => Vec::new(),
            Streamed::Nothing => {
                *is_done = true;
                Vec::new()
            }
            Streamed::Field(fields) => {
                *is_done = true;
                let id = id.clone();
                let Some(tool) = self.tools.get_mut(&id) else {
                    return Vec::new();
                };
                tool.call.input = fields;
                self.tool_facts(&id, "running", false, at)
            }
        }
    }

    fn close_block(&mut self, index: u64, at: &str) -> Vec<Fact> {
        let block = self
            .stream
            .as_mut()
            .and_then(|stream| stream.blocks.remove(&index));
        match block {
            Some(Block::Text(text)) => {
                let place = usize::from(text.kind == THOUGHT);
                let facts = match js_trim(&text.text).is_empty() {
                    true => Vec::new(),
                    false => self.write(&text, "completed", at),
                };
                if let Some(stream) = &mut self.stream {
                    stream.written[place].push(text);
                }
                facts
            }
            _ => Vec::new(),
        }
    }

    fn stream_event(&mut self, event: &Value, scene: &Scene, at: &str) -> Vec<Fact> {
        let index = event["index"].as_u64().unwrap_or_default();
        match thread::text(&event["type"]) {
            "message_start" => {
                let mut facts = self.recovered(at);
                facts.extend(self.break_off(at));
                let message = &event["message"];
                self.use_up(&message["usage"], scene, at);
                self.stream = Some(Stream {
                    id: thread::text(&message["id"]).to_owned(),
                    usage: message["usage"].clone(),
                    blocks: BTreeMap::new(),
                    counts: [0; 2],
                    written: Default::default(),
                });
                facts.extend(self.tell(at));
                facts
            }
            "content_block_start" => self.open_block(index, &event["content_block"], at),
            "content_block_delta" => {
                let delta = &event["delta"];
                match thread::text(&delta["type"]) {
                    "text_delta" => self.add_text(index, thread::text(&delta["text"]), at),
                    "thinking_delta" => self.add_text(index, thread::text(&delta["thinking"]), at),
                    "input_json_delta" => {
                        self.add_input(index, thread::text(&delta["partial_json"]), at)
                    }
                    _ => Vec::new(),
                }
            }
            "content_block_stop" => self.close_block(index, at),
            "message_delta" => {
                let Some(stream) = &mut self.stream else {
                    return Vec::new();
                };
                if stream.usage.is_null() || event["usage"].is_null() {
                    return Vec::new();
                }
                let merged = usage::merged(&stream.usage, &event["usage"]);
                stream.usage = merged.clone();
                self.use_up(&merged, scene, at);
                self.tell(at)
            }
            _ => Vec::new(),
        }
    }

    /// Ends what a message left open when another one begins.
    fn break_off(&mut self, at: &str) -> Vec<Fact> {
        let Some(mut stream) = self.stream.take() else {
            return Vec::new();
        };
        let mut facts = Vec::new();
        let is_whole = self.counts.contains_key(&stream.id);
        for block in std::mem::take(&mut stream.blocks).into_values() {
            if let Block::Text(text) = block
                && !js_trim(&text.text).is_empty()
            {
                facts.extend(self.write(&text, "completed", at));
                stream.written[usize::from(text.kind == THOUGHT)].push(text);
            }
        }
        if !is_whole {
            let [texts, _] = stream.written;
            let texts = texts
                .into_iter()
                .filter(|text| !js_trim(&text.text).is_empty());
            self.abandoned.extend(texts);
        }
        let open: Vec<String> = (self.tools.iter())
            .filter(|(_, tool)| tool.is_streamed)
            .map(|(id, _)| id.clone())
            .collect();
        for id in open {
            facts.extend(self.end_tool(&id, "failed", at));
        }
        facts
    }

    /// A message as a whole, which may have been told piece by piece before.
    fn assistant(&mut self, message: &Value, scene: &Scene, at: &str) -> Vec<Fact> {
        let uuid = thread::text(&message["uuid"]).to_owned();
        if !uuid.is_empty() && !self.seen.insert(uuid.clone()) {
            return Vec::new();
        }
        let body = &message["message"];
        let model = thread::text(&body["model"]);
        let mut facts = Vec::new();
        if model != "<synthetic>" {
            facts.extend(self.recovered(at));
            if !model.is_empty() {
                self.doc["model"] = scene.catalog.slug_of(model).into();
                if !self.models.iter().any(|known| known == model) {
                    self.models.push(model.to_owned());
                }
            }
        }
        if !uuid.is_empty() {
            self.doc["nativeTurnRef"] = reference(&uuid, "weak");
        }
        let id = thread::text(&body["id"]).to_owned();
        let is_streamed = self.stream.as_ref().is_some_and(|stream| stream.id == id);
        if !is_streamed {
            self.use_up(&body["usage"], scene, at);
            facts.extend(self.tell(at));
        }
        let mut counts = self.counts.get(&id).copied().unwrap_or_default();
        let mut loose = String::new();
        let none = Vec::new();
        for block in body["content"].as_array().unwrap_or(&none) {
            let kind = thread::text(&block["type"]);
            match kind {
                "text" | "thinking" => {
                    let place = usize::from(kind == "thinking");
                    let text = thread::text(&block[kind]);
                    let (found, known) = self.settle_text(&id, place, counts[place], text, at);
                    counts[place] += 1;
                    facts.extend(found);
                    if !known && place == 0 {
                        loose.push_str(text);
                    } else if !known && !js_trim(text).is_empty() {
                        let thought = Text {
                            kind: THOUGHT,
                            native: format!("{id}:thinking:{}", counts[1] - 1),
                            text: text.to_owned(),
                            since: at.to_owned(),
                        };
                        facts.extend(self.write(&thought, "completed", at));
                    }
                }
                "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                    let (id, name) = (thread::text(&block["id"]), thread::text(&block["name"]));
                    let shown = message["tool_use_meta"].as_array().into_iter().flatten();
                    let shown = shown.into_iter().find(|meta| meta["id"] == id);
                    let shown = shown.cloned().unwrap_or_default();
                    if name == "TodoWrite" {
                        let steps = tools::todos(&block["input"]);
                        if !steps.is_empty() {
                            facts.extend(self.plan("todo_list", id, json!({ "steps": steps }), at));
                        }
                    }
                    self.has_subagents |= matches!(name, "Agent" | "Task");
                    facts.extend(self.start_tool(
                        id,
                        name,
                        block["input"].clone(),
                        &shown,
                        false,
                        at,
                    ));
                }
                kind if kind.ends_with("_tool_result") => {
                    facts.extend(self.settle_tool(block, &Value::Null, kind, at));
                }
                _ => {}
            }
        }
        if !id.is_empty() {
            self.counts.insert(id, counts);
        }
        if !js_trim(&loose).is_empty() {
            facts.extend(self.withdraw(at));
            facts.extend(self.say_whole(&uuid, &loose, at));
        }
        facts
    }

    /// A text that did not come piece by piece.
    fn say_whole(&mut self, native: &str, text: &str, at: &str) -> Vec<Fact> {
        self.has_said = true;
        let text = Text {
            kind: TEXT,
            native: native.to_owned(),
            text: text.to_owned(),
            since: at.to_owned(),
        };
        self.write(&text, "completed", at)
    }

    /// Puts a text right that was told piece by piece, if it was.
    fn settle_text(
        &mut self,
        message: &str,
        place: usize,
        count: usize,
        whole: &str,
        at: &str,
    ) -> (Vec<Fact>, bool) {
        let name = ["text", "thinking"][place];
        let native = format!("{message}:{name}:{count}");
        let Some(stream) = self.stream.as_mut().filter(|stream| stream.id == message) else {
            return (Vec::new(), false);
        };
        if let Some(text) = stream.written[place]
            .iter_mut()
            .find(|text| text.native == native)
        {
            if text.text == whole || (whole.is_empty() && place == 1) {
                return (Vec::new(), true);
            }
            text.text = whole.to_owned();
            let text = Text {
                kind: text.kind,
                native,
                text: whole.to_owned(),
                since: text.since.clone(),
            };
            return (self.write(&text, "completed", at), true);
        }
        let index = stream.blocks.iter().find_map(|(index, block)| match block {
            Block::Text(text) if text.native == native => Some(*index),
            _ => None,
        });
        let Some(index) = index else {
            return (Vec::new(), false);
        };
        if let Some(Block::Text(text)) = stream.blocks.get_mut(&index)
            && !whole.is_empty()
        {
            text.text = whole.to_owned();
        }
        self.has_said |= place == 0;
        (self.close_block(index, at), true)
    }

    // ---- Tools

    fn tool_facts(&self, id: &str, status: &str, with_node: bool, at: &str) -> Vec<Fact> {
        let Some(tool) = self.tools.get(id) else {
            return Vec::new();
        };
        let node = &tool.node;
        let item = self.item(
            &ids::of_item("turn-item", DRIVER, id),
            node,
            status,
            at,
            tool.call.describe(status),
        );
        let mut facts = Vec::new();
        if with_node {
            facts.push(self.fact("node.updated", &node["id"], node.clone(), at));
        }
        facts.push(self.fact("turn-item.updated", &node["id"], item, at));
        facts
    }

    fn start_tool(
        &mut self,
        id: &str,
        name: &str,
        input: Value,
        shown: &Value,
        is_streamed: bool,
        at: &str,
    ) -> Vec<Fact> {
        let input = if input.is_null() { json!({}) } else { input };
        if let Some(tool) = self.tools.get_mut(id) {
            let is_new = !shown.is_null() && tool.call.shown != *shown;
            if (!tool.is_streamed || is_streamed) && !is_new {
                return Vec::new();
            }
            let before = tool.call.file();
            tool.call.input = input;
            if is_new {
                tool.call.shown = shown.clone();
            }
            tool.is_streamed = is_streamed;
            let is_change = tools::kinds(name).0 == "file_change";
            if is_change && !is_new && before.is_some() && before == tool.call.file() {
                return Vec::new();
            }
            return self.tool_facts(id, "running", false, at);
        }
        let node = node_of(
            &self.run,
            &self.id,
            &ids::of_item("node", DRIVER, id),
            "tool_call",
            reference(id, "strong"),
            at,
        );
        let mut call = Call::new(name, input);
        call.shown = shown.clone();
        let tool = Tool {
            call,
            node,
            is_streamed,
        };
        self.tools.insert(id.to_owned(), tool);
        self.tool_facts(id, "running", true, at)
    }

    fn end_tool(&mut self, id: &str, status: &str, at: &str) -> Vec<Fact> {
        let Some(tool) = self.tools.get_mut(id) else {
            return Vec::new();
        };
        let ended = json!({ "status": status, "completedAt": at });
        tool.node = with(&tool.node, ended);
        let facts = self.tool_facts(id, status, true, at);
        self.tools.remove(id);
        facts
    }

    /// What a tool gave back.
    fn settle_tool(&mut self, block: &Value, record: &Value, kind: &str, at: &str) -> Vec<Fact> {
        let id = thread::text(&block["tool_use_id"]).to_owned();
        let mut facts = Vec::new();
        if !self.tools.contains_key(&id) {
            if kind == "tool_result" {
                return facts;
            }
            let name = kind.trim_end_matches("_tool_result");
            facts.extend(self.start_tool(&id, name, json!({}), &Value::Null, false, at));
        }
        let Some(tool) = self.tools.get_mut(&id) else {
            return facts;
        };
        let content = block["content"].clone();
        tool.call.output = match record.is_null() {
            true => Output::Block(content),
            false => Output::Record {
                value: record.clone(),
                text: content,
            },
        };
        let has_failed = block["is_error"] == true
            || (kind != "tool_result"
                && thread::text(&block["content"]["type"]).ends_with("_error"));
        let status = if has_failed { "failed" } else { "completed" };
        let changes = (!has_failed).then(|| tool.call.clone());
        facts.extend(self.end_tool(&id, status, at));
        if let Some(call) = changes
            && tools::change_tasks(&mut self.tasks, &call)
        {
            let steps = self.tasks.clone();
            let native = format!("claude-tasks:{}", self.id);
            facts.extend(self.plan_as(
                "todo_list",
                &native,
                &native,
                json!({ "steps": steps }),
                at,
            ));
        }
        facts
    }

    fn results(&mut self, message: &Value, at: &str) -> Vec<Fact> {
        let blocks = message["message"]["content"].as_array();
        let results: Vec<&Value> = (blocks.into_iter().flatten())
            .filter(|block| thread::text(&block["type"]).ends_with("tool_result"))
            .collect();
        let mut facts = Vec::new();
        for block in &results {
            // The record belongs to the message, so it is whose only when there is one.
            let record = match results.len() {
                1 => &message["tool_use_result"],
                _ => &Value::Null,
            };
            let kind = thread::text(&block["type"]);
            facts.extend(self.settle_tool(block, record, kind, at));
        }
        facts
    }

    // ---- Plans

    fn plan(&mut self, kind: &str, tool: &str, fields: Value, at: &str) -> Vec<Fact> {
        self.plan_as(kind, &format!("{kind}:{tool}"), tool, fields, at)
    }

    fn plan_as(
        &mut self,
        kind: &str,
        native: &str,
        shown: &str,
        fields: Value,
        at: &str,
    ) -> Vec<Fact> {
        let mut facts = Vec::new();
        let is_todo = kind == "todo_list";
        let before = self
            .plans
            .iter()
            .position(|known| known.plan["kind"] == *kind);
        let before = before.map(|at| self.plans.remove(at));
        if let Some(before) = &before
            && before.native != native
            && (is_todo || before.plan["status"] != "completed")
            && before.plan["status"] != "completed"
        {
            let plan = with(&before.plan, json!({ "status": "superseded" }));
            facts.push(self.fact("plan.updated", &before.about, plan, at));
        }
        let steps = fields["steps"].as_array();
        let is_done = steps.is_some_and(|steps| {
            !steps.is_empty() && steps.iter().all(|step| step["status"] == "completed")
        });
        let id = match &before {
            Some(before) if before.native == native => before.plan["id"].clone(),
            _ => {
                let (thread, run) = (&self.run["threadId"], &self.run["id"]);
                ids::plan(thread::text(thread), DRIVER, thread::text(run)).into()
            }
        };
        let node = node_of(
            &self.run,
            &self.id,
            &ids::of_item("node", DRIVER, native),
            if is_todo { kind } else { "plan" },
            reference(shown, "strong"),
            at,
        );
        let node = with(&node, json!({ "status": "completed", "completedAt": at }));
        let mut plan = json!({
            "id": id,
            "threadId": self.run["threadId"],
            "runId": self.run["id"],
            "nodeId": node["id"],
            "status": if is_done { "completed" } else { "active" },
            "kind": kind,
        });
        let mut item = json!({ "type": kind, "planId": id });
        if is_todo {
            let old = before
                .as_ref()
                .and_then(|before| before.plan["steps"].as_array());
            let steps = steps.into_iter().flatten().enumerate();
            let steps: Vec<Value> = steps
                .map(|(place, step)| timed(step.clone(), old.and_then(|old| old.get(place)), at))
                .collect();
            plan["steps"] = steps.into();
            plan["reportedByRunId"] = self.run["id"].clone();
            item["steps"] = fields["steps"].clone();
        } else {
            plan["markdown"] = fields["markdown"].clone();
            item["markdown"] = fields["markdown"].clone();
            item["streaming"] = false.into();
        }
        let item = self.item(
            &ids::of_item("turn-item", DRIVER, native),
            &node,
            "completed",
            at,
            item,
        );
        let about = node["id"].clone();
        facts.push(self.fact("node.updated", &about, node, at));
        facts.push(self.fact("plan.updated", &about, plan.clone(), at));
        facts.push(self.fact("turn-item.updated", &about, item, at));
        self.plans.push(Planned {
            native: native.to_owned(),
            plan,
            about,
        });
        facts
    }

    pub fn propose(&mut self, tool: &str, markdown: &str, at: &str) -> Vec<Fact> {
        self.plan("proposed_plan", tool, json!({ "markdown": markdown }), at)
    }

    // ---- Questions

    /// The tool a question is about, which may not have been told of yet.
    pub fn asks_about(&mut self, request: &Value, at: &str) -> Vec<Fact> {
        let (id, name) = (
            thread::text(&request["tool_use_id"]),
            thread::text(&request["tool_name"]),
        );
        self.start_tool(id, name, request["input"].clone(), &Value::Null, false, at)
    }

    /// Puts a question to the user.
    pub fn ask(
        &mut self,
        call: &str,
        session: &str,
        request: &Value,
        (kind, shown): (&str, Value),
        at: &str,
    ) -> Vec<Fact> {
        let native = thread::text(&request["tool_use_id"]);
        let id = ids::runtime_request(DRIVER, &self.id, Some(native));
        let is_input = kind == "user_input";
        let (node_kind, item_kind) = match is_input {
            true => ("user_input_request", "user_input_request"),
            false => ("approval_request", "approval_request"),
        };
        let node = node_of(
            &self.run,
            &self.id,
            &ids::of_request("node", &id),
            node_kind,
            reference(native, "strong"),
            at,
        );
        let parent = self.tools.get(native).map(|tool| tool.node["id"].clone());
        let node = with(
            &node,
            json!({
                "parentNodeId": parent.unwrap_or_else(|| self.run["rootNodeId"].clone()),
                "status": "waiting",
                "runtimeRequestId": id,
            }),
        );
        let mut response = json!({ "type": "live", "providerSessionId": session });
        if !is_input {
            response["supportsFeedback"] = true.into();
        }
        let row = json!({
            "id": id,
            "nodeId": node["id"],
            "providerTurnId": self.id,
            "nativeRequestRef": reference(native, "strong"),
            "kind": kind,
            "status": "pending",
            "responseCapability": response,
            "createdAt": at,
            "resolvedAt": null,
        });
        let fields = with(&json!({ "type": item_kind, "requestId": id }), shown);
        let item = self.item(
            &ids::of_request("turn-item", &id),
            &node,
            "waiting",
            at,
            fields,
        );
        let facts = vec![
            ("node.updated", node),
            ("runtime-request.updated", row),
            ("turn-item.updated", item),
        ];
        let asked = Asked {
            call: call.to_owned(),
            request: request.clone(),
            facts: facts.clone(),
        };
        let about = facts[0].1["id"].clone();
        self.asked.insert(id, asked);
        let facts = facts.into_iter();
        facts
            .map(|(kind, payload)| self.fact(kind, &about, payload, at))
            .collect()
    }

    /// The program took a question back.
    pub fn dropped(&mut self, call: &str, at: &str) -> Vec<Fact> {
        let id = self.asked.iter().find(|(_, asked)| asked.call == call);
        let Some(id) = id.map(|(id, _)| id.clone()) else {
            return Vec::new();
        };
        let Some(asked) = self.asked.remove(&id) else {
            return Vec::new();
        };
        let about = asked.facts[0].1["id"].clone();
        let order = [1, 0, 2].map(|place| asked.facts[place].clone());
        let ended = order.into_iter().map(|(kind, row)| {
            let ended = match kind {
                "runtime-request.updated" => json!({ "status": "cancelled", "resolvedAt": at }),
                "node.updated" => json!({ "status": "cancelled", "completedAt": at }),
                _ => json!({ "status": "cancelled", "completedAt": at, "updatedAt": at }),
            };
            self.fact(kind, &about, with(&row, ended), at)
        });
        ended.collect()
    }

    // ---- Trouble and notices

    fn retried(&mut self, message: &Value, at: &str) -> Vec<Fact> {
        let retry = json!({
            "attempt": message["attempt"],
            "maxAttempts": message["max_retries"],
            "retryDelayMs": message["retry_delay_ms"],
        });
        let since = self.retry.as_ref().map(|item| item["startedAt"].clone());
        let mut node = self.root(Value::Null, at);
        if let Some(since) = since {
            node["startedAt"] = since;
        }
        let native = format!("terminal-failure:{}", self.id);
        let item = self.item(
            &ids::of_item("turn-item", DRIVER, &native),
            &node,
            "running",
            at,
            json!({
                "title": "Provider retry",
                "type": "error",
                "failure": failures::of_retry(message),
                "retry": retry,
            }),
        );
        self.retry = Some(item.clone());
        vec![self.fact("turn-item.updated", &node["id"], item, at)]
    }

    fn end_retry(&mut self, status: &str, at: &str) -> Vec<Fact> {
        let Some(item) = self.retry.take() else {
            return Vec::new();
        };
        let title = match status {
            "completed" => "Provider recovered",
            _ => "Provider retry",
        };
        let ended = json!({
            "status": status, "title": title, "completedAt": at, "updatedAt": at,
        });
        vec![self.fact(
            "turn-item.updated",
            &self.run["rootNodeId"],
            with(&item, ended),
            at,
        )]
    }

    fn recovered(&mut self, at: &str) -> Vec<Fact> {
        self.end_retry("completed", at)
    }

    fn notice(&self, native: &str, text: &str, level: Option<&str>, at: &str) -> Vec<Fact> {
        let node = with(
            &self.root(reference(native, "weak"), at),
            json!({ "completedAt": at }),
        );
        let mut fields = json!({ "type": "system_notice", "title": text, "message": text });
        if let Some(level) = level {
            fields["level"] = level.into();
        }
        let id = ids::of_item("turn-item", DRIVER, native);
        let item = self.item(&id, &node, "completed", at, fields);
        vec![self.fact("turn-item.updated", &node["id"], item, at)]
    }

    // ---- Compaction

    fn begin_compaction(&self, native: &str, at: &str) -> Value {
        let node = self.root(reference(native, "strong"), at);
        let fields = json!({
            "title": "Compacting context", "type": "compaction", "driver": DRIVER,
        });
        self.item(
            &ids::of_item("turn-item", DRIVER, native),
            &node,
            "running",
            at,
            fields,
        )
    }

    fn end_compaction(&mut self, status: &str, summary: &str, at: &str) -> Vec<Fact> {
        let Some(item) = self.compaction.take_if(|item| item["status"] == "running") else {
            return Vec::new();
        };
        let title = match status {
            "completed" => "Context compacted",
            "failed" => "Context compaction failed",
            _ => "Context compaction stopped",
        };
        let mut item = with(
            &item,
            json!({ "status": status, "title": title, "completedAt": at, "updatedAt": at }),
        );
        if !summary.is_empty() {
            item["summary"] = summary.into();
        }
        if status == "completed" {
            self.compaction = Some(item.clone());
        }
        vec![self.fact("turn-item.updated", &self.run["rootNodeId"], item, at)]
    }

    fn compact_status(&mut self, message: &Value, at: &str) -> Vec<Fact> {
        if message["status"] == "compacting" {
            if self
                .compaction
                .as_ref()
                .is_some_and(|item| item["status"] == "running")
            {
                return Vec::new();
            }
            let item = self.begin_compaction(thread::text(&message["uuid"]), at);
            self.compaction = Some(item.clone());
            return vec![self.fact("turn-item.updated", &self.run["rootNodeId"], item, at)];
        }
        let has_ended = !message["compact_result"].is_null()
            || (message["status"].is_null() && message["permissionMode"].is_null());
        if !has_ended {
            return Vec::new();
        }
        match thread::text(&message["compact_result"]) {
            "success" => self.end_compaction("completed", "", at),
            "failed" if !self.is_stopping() => {
                let why = js_trim(thread::text(&message["compact_error"])).to_owned();
                self.end_compaction("failed", &why, at)
            }
            _ => self.end_compaction("interrupted", "", at),
        }
    }

    fn compacted(&mut self, message: &Value, scene: &Scene, at: &str) -> Vec<Fact> {
        let known = self.compaction.take();
        let item =
            known.unwrap_or_else(|| self.begin_compaction(thread::text(&message["uuid"]), at));
        let about = &message["compact_metadata"];
        let mut facts = Vec::new();
        if let Some(stream) = &mut self.stream {
            stream.usage = Value::Null;
        }
        let after = usage::count(&about["post_tokens"]).filter(|after| *after > 0);
        if let Some(after) = after {
            self.doc["tokenUsage"] = usage::of_count(after, self.window, scene.compact_at, at);
            facts.extend(self.tell(at));
        }
        let ended = match item["completedAt"].is_null() {
            true => at.into(),
            false => item["completedAt"].clone(),
        };
        let mut item = with(
            &item,
            json!({
                "status": "completed",
                "title": "Context compacted",
                "completedAt": ended,
                "updatedAt": at,
            }),
        );
        if !about["pre_tokens"].is_null() {
            item["beforeTokenCount"] = about["pre_tokens"].clone();
        }
        if let Some(after) = after {
            item["afterTokenCount"] = after.into();
        }
        facts.push(self.fact("turn-item.updated", &self.run["rootNodeId"], item, at));
        facts
    }

    fn system(&mut self, message: &Value, scene: &Scene, at: &str) -> Vec<Fact> {
        match thread::text(&message["subtype"]) {
            "status" => self.compact_status(message, at),
            "compact_boundary" => self.compacted(message, scene, at),
            "api_retry" => self.retried(message, at),
            "permission_denied" => {
                let (why, said) = (&message["decision_reason"], &message["message"]);
                let why = js_trim(thread::text(why));
                let why = if why.is_empty() {
                    thread::text(said)
                } else {
                    why
                };
                let tool = thread::text(&message["tool_name"]);
                let notice = format!("Claude Code blocked {tool}: {}", tools::cut(why, 400));
                let native = format!(
                    "permission-denied:{}",
                    thread::text(&message["tool_use_id"])
                );
                let known = self.blocked.iter().find(|(known, _)| *known == notice);
                let native = known.map_or(native, |(_, native)| native.clone());
                let facts = self.notice(&native, &notice, Some("info"), at);
                self.blocked.retain(|(known, _)| *known != notice);
                self.blocked.push((notice, native));
                facts
            }
            "informational" | "model_refusal_fallback" if message["level"] != "info" => {
                let text = js_trim(thread::text(&message["content"]));
                let text = match text {
                    "" => js_trim(thread::text(&message["message"])),
                    text => text,
                };
                match text.is_empty() {
                    true => Vec::new(),
                    false => self.notice(thread::text(&message["uuid"]), text, None, at),
                }
            }
            _ => Vec::new(),
        }
    }

    // ---- The end

    fn end_steers(&mut self, status: &str, at: &str) -> Vec<Fact> {
        let mut facts = Vec::new();
        for steer in std::mem::take(&mut self.steers) {
            if !steer.is_read {
                facts.extend(self.steer_fact(&steer.item, status, at));
                if status == "cancelled" {
                    self.unread.push(steer.item);
                }
            }
        }
        facts
    }

    fn steer_fact(&self, item: &Value, status: &str, at: &str) -> Vec<Fact> {
        let ended = json!({ "status": status, "completedAt": at, "updatedAt": at });
        vec![self.fact("turn-item.updated", &item["nodeId"], with(item, ended), at)]
    }

    fn read(&mut self, uuid: &str, at: &str) -> Vec<Fact> {
        let steer = self
            .steers
            .iter_mut()
            .find(|steer| steer.uuid == uuid && !steer.is_read);
        let Some(steer) = steer else {
            return Vec::new();
        };
        steer.is_read = true;
        let item = steer.item.clone();
        self.steer_fact(&item, "completed", at)
    }

    /// Everything the turn still has to say, with what it ends as.
    fn finish(&mut self, mut end: End, result: Option<&Value>, at: &str) -> Said {
        let is_done = end.status == "completed";
        let mut facts = Vec::new();
        if let Some(stream) = self.stream.take() {
            for block in stream.blocks.into_values() {
                if let Block::Text(text) = block
                    && !js_trim(&text.text).is_empty()
                {
                    let status = if is_done { "completed" } else { "interrupted" };
                    facts.extend(self.write(&text, status, at));
                }
            }
        }
        match end.status {
            "completed" => facts.extend(self.end_steers("completed", at)),
            _ => facts.extend(self.end_steers("cancelled", at)),
        }
        let why = result.filter(|result| result["subtype"] == "success");
        let why = why.map_or("", |result| js_trim(thread::text(&result["result"])));
        let compaction = if is_done { "failed" } else { end.status };
        facts.extend(self.end_compaction(compaction, why, at));
        if matches!(end.status, "completed" | "failed") {
            let mut open: Vec<(String, String)> = (self.tools.iter())
                .map(|(id, tool)| (thread::text(&tool.node["startedAt"]).to_owned(), id.clone()))
                .collect();
            open.sort();
            for (_, id) in open {
                facts.extend(self.end_tool(&id, "failed", at));
            }
        }
        if let Some(result) = result
            && let Some(text) = result["result"].as_str()
            && is_done
            && !self.has_said
            && result["is_error"] != true
            && !js_trim(text).is_empty()
        {
            facts.extend(self.say_whole(thread::text(&result["uuid"]), text, at));
        }
        match end.status {
            "failed" => {
                if let Some(item) = self.retry.take() {
                    end.item = json!({ "retry": item["retry"], "startedAt": item["startedAt"] });
                }
            }
            status => facts.extend(self.end_retry(status, at)),
        }
        if is_done {
            for (text, native) in std::mem::take(&mut self.blocked) {
                facts.extend(self.notice(&native, &text, Some("warning"), at));
            }
        }
        let spent = usage::growth(self.before.as_ref(), self.now.as_ref());
        let turn = usage::Turn {
            result,
            status: end.status,
            has_subagents: self.has_subagents,
            earlier: &self.earlier,
            models: &self.models,
            spent,
        };
        let has_cursor = self.doc["nativeTurnRef"]["nativeId"] != *self.native;
        let mut last = json!({ "turnTokenUsage": turn.usage() });
        if let Some(model) = self.doc.get("model") {
            last["model"] = model.clone();
        }
        last["nativeTurnRef"] = match has_cursor {
            true => self.doc["nativeTurnRef"].clone(),
            false if end.status == "interrupted" && self.has_begun => {
                let native = format!("{}{STOPPED_PROMPT}{}", self.native, self.prompt);
                reference(&native, "weak")
            }
            false => reference(&self.native, "weak"),
        };
        end.turn = last;
        Said::End(facts, Box::new(end))
    }

    /// Whether the program goes on after a result with a message that came
    /// into the turn.
    fn goes_on(&self, result: &Value, status: &str) -> bool {
        let waits = self.steers.iter().any(|steer| !steer.is_read);
        if !waits || self.is_stopping() {
            return false;
        }
        if result["terminal_reason"] == "aborted_streaming" {
            return true;
        }
        let echoed = result["user_message_uuids"].as_array();
        let echoes = echoed.is_some() || result["user_message_uuid"].is_string();
        status == "completed" && echoes
    }

    fn result(&mut self, result: &Value, scene: &Scene, at: &str) -> Said {
        let echoed = result["user_message_uuids"].as_array();
        let echoed: Vec<&str> = match echoed {
            Some(list) => list.iter().filter_map(Value::as_str).collect(),
            None => result["user_message_uuid"].as_str().into_iter().collect(),
        };
        let is_own =
            |uuid: &str| uuid == self.prompt || self.steers.iter().any(|steer| steer.uuid == uuid);
        // The program answers work of its own in between.
        if !echoed.is_empty() && !echoed.iter().any(|uuid| is_own(uuid)) {
            return Said::Facts(Vec::new());
        }
        let mut facts = Vec::new();
        for uuid in echoed {
            facts.extend(self.read(uuid, at));
        }
        self.now = usage::ledger(result).or(self.now.take());
        let model = self.models.last().cloned().unwrap_or_default();
        if self.window.is_none()
            && let Some(window) = usage::window_of(result, &model)
        {
            self.window = Some(window);
            if let Some(usage) = self.doc.get_mut("tokenUsage") {
                usage["maxTokens"] = window.into();
                usage["updatedAt"] = at.into();
            }
            facts.extend(self.tell(at));
        }
        let mut status = failures::status(result);
        if self.is_stopping() {
            status = "interrupted";
        } else if self.goes_on(result, status) {
            self.earlier.push(result["usage"].clone());
            facts.extend(self.break_off(at));
            return Said::Facts(facts);
        }
        if status == "completed" && self.steers.iter().any(|steer| !steer.is_read) {
            facts.extend(self.end_steers("completed", at));
        }
        let mut end = End::of(status);
        if status == "failed" {
            end.failure = Some(failures::of_result(result));
        }
        let _ = scene;
        match self.finish(end, Some(result), at) {
            Said::End(more, end) => {
                facts.extend(more);
                Said::End(facts, end)
            }
            said => said,
        }
    }

    /// The turn ends without a word of Claude's.
    pub fn cut_short(&mut self, end: End, at: &str) -> (Vec<Fact>, End) {
        match self.finish(end, None, at) {
            Said::End(facts, end) => (facts, *end),
            Said::Facts(facts) => (facts, End::of("interrupted")),
        }
    }

    pub fn hear(&mut self, message: &Value, scene: &Scene, at: &str) -> Said {
        // What a subagent does is not told of: its own thread is not ported.
        if !message["parent_tool_use_id"].is_null() {
            return Said::Facts(Vec::new());
        }
        self.has_begun = true;
        Said::Facts(match thread::text(&message["type"]) {
            "stream_event" => self.stream_event(&message["event"], scene, at),
            "assistant" => self.assistant(message, scene, at),
            "user" => {
                let mut facts = self.read(thread::text(&message["uuid"]), at);
                facts.extend(self.results(message, at));
                facts
            }
            "system" => self.system(message, scene, at),
            "command_lifecycle" if message["state"] == "started" => {
                self.read(thread::text(&message["command_uuid"]), at)
            }
            "result" => return self.result(message, scene, at),
            _ => Vec::new(),
        })
    }
}
