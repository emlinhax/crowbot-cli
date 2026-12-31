//! Only the complete rename of the opened file can be committed with one atomic save.

use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::SystemTime;

use serde_json::{Value, json};
use url::Url;

use super::{Args, Check, Output, Refusal, TEXT, ToolCx, byte_column, target};
use crate::config::limits;
use crate::io::{fs, lsp};
use crate::live::prompt::Prompts;
use crate::permission::catalog;
use crate::text::{diff, template::fill};
use crate::tools::write::save;

#[derive(Default)]
pub(super) struct Cache(Mutex<Vec<Preview>>);

struct Preview {
    owner: Weak<Prompts>,
    session: String,
    id: String,
    path: String,
    file: target::Target,
    modified: SystemTime,
    before: String,
    after: String,
    diff: String,
    checked_call: Option<String>,
}

impl Preview {
    fn matches(&self, cx: &ToolCx<'_>, args: &Args) -> bool {
        self.owner.ptr_eq(&Arc::downgrade(&cx.shared.prompts))
            && self.session == cx.plan_file
            && self.path == args.path
            && args.preview_id.as_deref() == Some(self.id.as_str())
            && apply_args(args)
    }

    fn validate(&self, cx: &ToolCx<'_>, args: &Args) -> Result<(), String> {
        let input = args.input(&cx.app.paths)?;
        let file = &self.file;
        if input.file.path != file.path
            || input.file.shown != file.shown
            || !direct(&input.root, &args.path, &input.file)
        {
            return Err(TEXT.stale.clone());
        }
        cx.files().check_fresh(&file.path, &file.shown)?;
        if !self.unchanged() {
            return Err(TEXT.stale.clone());
        }
        Ok(())
    }

    fn unchanged(&self) -> bool {
        let path = &self.file.path;
        fs::file_stats(path) == Some((self.before.len() as u64, Some(self.modified)))
            && lsp::source(path, limits::get().tools.symbol_file_bytes.value)
                .is_ok_and(|text| text.as_deref() == Some(self.before.as_str()))
    }
}

fn apply_args(args: &Args) -> bool {
    args.preview_id.as_deref().is_some_and(|id| !id.is_empty())
        && args.line.is_none()
        && args.column.is_none()
        && args.query.is_none()
        && args.new_name.is_none()
}

// The original spelling must designate the canonical project file without any link hops.
fn direct(root: &Path, raw: &str, file: &target::Target) -> bool {
    !file.link
        && !file.outside
        && root.join(raw) == file.path
        && root.join(&file.shown) == file.path
        && !file.shown.chars().any(char::is_control)
        && file
            .path
            .strip_prefix(root)
            .is_ok_and(|relative| relative.ancestors().all(|p| !fs::is_link(&root.join(p))))
}

impl Cache {
    // A frontend reuses its prompts across conversations; the plan path names the transcript.
    pub(super) fn clear(&self, cx: &ToolCx<'_>) {
        let owner = Arc::downgrade(&cx.shared.prompts);
        self.0
            .lock()
            .unwrap()
            .retain(|p| p.owner.strong_count() != 0 && !p.owner.ptr_eq(&owner));
    }

    pub(super) fn offer(
        &self,
        cx: &ToolCx<'_>,
        args: &Args,
        file: target::Target,
        (modified, before): (SystemTime, String),
        result: &Value,
        out: &mut Output,
    ) {
        let root = fs::canonical(&cx.app.paths.project);
        if !direct(&root, &args.path, &file) || fs::canonical(&file.path) != file.path {
            return;
        }
        let Ok(uri) = Url::from_file_path(&file.path) else {
            return;
        };
        let Some(after) = replacement(args, &before, uri.as_str(), result) else {
            return;
        };
        let id = crate::session::entry::new_id();
        let note = fill(&TEXT.ready, &[("id", &id)]);
        let diff = diff::unified(&before, &after, &file.shown);
        let limits = &limits::get().tools;
        if diff.is_empty()
            || diff.len() > limits.max_bytes.value
            || diff.lines().count() > limits.max_lines.value
            || out.content.len() + note.len() > limits.max_bytes.value
            || out
                .content
                .lines()
                .any(|line| line.ends_with(crate::text::shorten::MARK))
        {
            return;
        }
        let preview = Preview {
            owner: Arc::downgrade(&cx.shared.prompts),
            session: cx.plan_file.to_owned(),
            id: id.clone(),
            path: args.path.clone(),
            file,
            modified,
            before,
            after,
            diff,
            checked_call: None,
        };
        if preview.unchanged() {
            self.0.lock().unwrap().push(preview);
            out.content.push_str(&note);
            out.details = Some(json!({"preview_id":id}));
        }
    }

    pub(super) fn check(&self, args: &Args, cx: &ToolCx<'_>) -> Result<Check, Refusal> {
        if !apply_args(args) {
            return Err(Refusal::InvalidArgs(TEXT.apply_args.clone()));
        }
        let mut pending = self.0.lock().unwrap();
        let preview = pending
            .iter_mut()
            .find(|p| p.matches(cx, args))
            .ok_or_else(|| TEXT.stale.clone())?;
        // A batch checks the next call for conflicts before running the one already approved.
        if preview
            .checked_call
            .as_deref()
            .is_some_and(|id| id != cx.call_id)
        {
            return Err(TEXT.stale.clone().into());
        }
        preview.validate(cx, args)?;
        let mut asks = target::asks(catalog::READ.name, &preview.file);
        asks.extend(target::asks(catalog::EDIT.name, &preview.file));
        preview.checked_call = Some(cx.call_id.to_owned());
        Ok(Check::new(asks)
            .with_preview(preview.diff.clone())
            .confirmed())
    }

    pub(super) async fn apply(&self, args: &Args, cx: &ToolCx<'_>) -> Result<Output, String> {
        let checked =
            |p: &Preview| p.matches(cx, args) && p.checked_call.as_deref() == Some(cx.call_id);
        let (path, shown) = {
            let pending = self.0.lock().unwrap();
            let preview = pending
                .iter()
                .find(|p| checked(p))
                .ok_or_else(|| TEXT.stale.clone())?;
            (preview.file.path.clone(), preview.file.shown.clone())
        };
        let _guard = cx.files().claim(&path, &shown).await?;
        let mut pending = self.0.lock().unwrap();
        let index = pending
            .iter()
            .position(checked)
            .ok_or_else(|| TEXT.stale.clone())?;
        let preview = pending.swap_remove(index);
        preview.validate(cx, args)?;
        if cx.cancel.is_cancelled() {
            return Ok(Output::cancelled());
        }
        save(cx, &preview.file, &preview.after)?;
        Ok(
            Output::ok(fill(&TEXT.applied, &[("path", &preview.file.shown)]))
                .with_details(json!({"diff":preview.diff})),
        )
    }
}

// Never apply the filtered display: a skipped file, operation or annotation invalidates it all.
fn edits<'a>(result: &'a Value, uri: &str) -> Option<&'a [Value]> {
    if result.as_object()?.len() != 1 {
        return None;
    }
    if let Some(changes) = result.get("changes") {
        if changes.as_object()?.len() != 1 {
            return None;
        }
        return Some(changes.get(uri)?.as_array()?);
    }
    let [change] = result["documentChanges"].as_array()?.as_slice() else {
        return None;
    };
    let doc = &change["textDocument"];
    if change.as_object()?.len() != 2
        || doc["uri"].as_str()? != uri
        // The pool does not expose the opened document version to this layer.
        || !doc["version"].is_null()
        || !doc.as_object()?.keys().all(|k| matches!(k.as_str(), "uri" | "version"))
    {
        return None;
    }
    Some(change["edits"].as_array()?)
}

fn replacement(args: &Args, before: &str, uri: &str, result: &Value) -> Option<String> {
    let limits = &limits::get().tools;
    let edits = edits(result, uri)?;
    let name = args.new_name.as_deref()?;
    if edits.is_empty()
        || edits.len() > limits.max_results.value
        || before.len() > limits.symbol_file_bytes.value
        || before.lines().any(|line| line.contains('\r'))
    {
        return None;
    }
    let cursor = (args.line?.get() - 1, args.column?.get() - 1);
    let mut spans = Vec::with_capacity(edits.len());
    let mut at_cursor = false;
    for edit in edits {
        let range = &edit["range"];
        let (start, end) = lsp::range(range)?;
        if edit.as_object()?.len() != 2
            || edit["newText"].as_str()? != name
            || range.as_object()?.len() != 2
            || range["start"].as_object()?.len() != 2
            || range["end"].as_object()?.len() != 2
            || start.0 != end.0
            || start == end
        {
            return None;
        }
        at_cursor |= start <= cursor && cursor <= end;
        spans.push((start.0, start.1, end.1));
    }
    if !at_cursor {
        return None;
    }
    spans.sort_unstable();
    let mut lines = before.split_inclusive('\n');
    let mut row = lines.next()?;
    let mut number = 0;
    let mut offset = 0;
    let mut previous = 0;
    let mut old = None;
    let mut after = String::with_capacity(before.len());
    let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    for (line, start, end) in spans {
        while number < line {
            offset += row.len();
            row = lines.next()?;
            number += 1;
        }
        let text = row.trim_end_matches(['\r', '\n']);
        let start = offset + byte_column(text, start)?;
        let end = offset + byte_column(text, end)?;
        let word = &before[start..end];
        if start < previous
            || word == name
            || !word.chars().all(ident)
            || before[..start].ends_with(ident)
            || before[end..].starts_with(ident)
            || old.replace(word).is_some_and(|other| other != word)
        {
            return None;
        }
        after.push_str(&before[previous..start]);
        after.push_str(name);
        previous = end;
    }
    after.push_str(&before[previous..]);
    (after.len() <= limits.symbol_file_bytes.value).then_some(after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::trust;
    use crate::permission::gate::Ask;
    use crate::tools::lsp::{Lsp, Operation, render};
    use crate::tools::testing::Project;

    fn request() -> Args {
        serde_json::from_value(json!({
            "operation":"rename_preview", "path":"a.ts", "line":1, "column":4, "new_name":"next"
        }))
        .unwrap()
    }

    fn edit(line: u32, start: u32, end: u32) -> Value {
        json!({"range":{
            "start":{"line":line,"character":start},
            "end":{"line":line,"character":end}
        },"newText":"next"})
    }

    const SOURCE: &str = "😀 old\r\nold();\r\n";

    fn offer(project: &Project, tool: &Lsp) -> Value {
        let cx = project.cx();
        trust::trust(&cx.app.paths).unwrap();
        let args = request();
        let input = args.input(&cx.app.paths).unwrap();
        let file = input.file;
        let uri = Url::from_file_path(&file.path).unwrap();
        let result = json!({"changes":{(uri.as_str()):[edit(1,0,3),edit(0,3,6)]}});
        let mut out = render(Operation::RenamePreview, &input.root, &file.shown, &result);
        let source = (fs::modified(&file.path).unwrap(), project.read("a.ts"));
        tool.rename.clear(&cx);
        tool.rename
            .offer(&cx, &args, file, source, &result, &mut out);
        let id = out.details.unwrap()["preview_id"].clone();
        assert!(out.content.contains(id.as_str().unwrap()));
        json!({"operation":"rename_apply", "path":"a.ts", "preview_id":id})
    }

    #[tokio::test]
    async fn apply_needs_a_read_and_confirmation_for_this_exact_diff_once() {
        let project = Project::new();
        project.write("a.ts", SOURCE);
        let tool = Lsp::default();
        let args = offer(&project, &tool);
        assert!(project.check(&tool, &args).is_err());
        project
            .run(&crate::tools::read::Read, json!({"path":"a.ts"}))
            .await;
        assert!(project.run(&tool, args.clone()).await.is_error);
        let check = project.check(&tool, &args).unwrap();
        assert!(check.confirm);
        assert_eq!(
            check.asks,
            [Ask::new("read", "a.ts"), Ask::new("edit", "a.ts")]
        );
        let expected = "😀 next\r\nnext();\r\n";
        assert_eq!(check.preview, Some(diff::unified(SOURCE, expected, "a.ts")));
        assert_eq!(project.read("a.ts"), SOURCE);
        let out = project.run(&tool, args.clone()).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(project.read("a.ts"), expected);
        assert!(project.check(&tool, &args).is_err());
    }

    #[tokio::test]
    async fn a_speculative_second_apply_cannot_steal_the_confirmed_preview() {
        let project = Project::new();
        project.write("a.ts", SOURCE);
        let tool = Lsp::default();
        let args = serde_json::from_value(offer(&project, &tool)).unwrap();
        project
            .run(&crate::tools::read::Read, json!({"path":"a.ts"}))
            .await;
        let first = project.cx();
        let mut second = project.cx();
        second.call_id = "second";
        assert!(tool.rename.check(&args, &first).unwrap().confirm);
        assert!(tool.rename.check(&args, &second).is_err());
        assert!(tool.rename.apply(&args, &second).await.is_err());
        assert_eq!(project.read("a.ts"), SOURCE);
        tool.rename.apply(&args, &first).await.unwrap();
        assert_eq!(project.read("a.ts"), "😀 next\r\nnext();\r\n");
        assert!(tool.rename.check(&args, &second).is_err());
        assert!(tool.rename.apply(&args, &first).await.is_err());
    }

    #[tokio::test]
    async fn superseded_foreign_and_changed_previews_never_write() {
        let project = Project::new();
        project.write("a.ts", SOURCE);
        let tool = Lsp::default();
        let old = offer(&project, &tool);
        let args = offer(&project, &tool);
        project
            .run(&crate::tools::read::Read, json!({"path":"a.ts"}))
            .await;
        assert!(project.check(&tool, &old).is_err());
        let mut cx = project.cx();
        cx.plan_file = "different-session.md";
        let parsed = serde_json::from_value(args.clone()).unwrap();
        assert!(tool.rename.check(&parsed, &cx).is_err());
        project.check(&tool, &args).unwrap();
        project.write("a.ts", "😀 new\r\nnew();\r\n");
        project
            .run(&crate::tools::read::Read, json!({"path":"a.ts"}))
            .await;
        assert!(project.run(&tool, args).await.is_error);
        assert_eq!(project.read("a.ts"), "😀 new\r\nnew();\r\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_swapped_after_confirmation_is_refused_even_inside_the_project() {
        let project = Project::new();
        project.write("a.ts", SOURCE);
        project.write("b.ts", SOURCE);
        let tool = Lsp::default();
        let args = offer(&project, &tool);
        project
            .run(&crate::tools::read::Read, json!({"path":"a.ts"}))
            .await;
        project.check(&tool, &args).unwrap();
        let path = project.app.paths.project.join("a.ts");
        fs::remove(&path).unwrap();
        std::os::unix::fs::symlink("b.ts", &path).unwrap();
        assert!(project.run(&tool, args).await.is_error);
        assert!(fs::is_link(&path));
        assert_eq!(project.read("b.ts"), SOURCE);
    }

    #[test]
    fn only_a_complete_unambiguous_local_workspace_edit_is_applicable() {
        let uri = "file:///a.ts";
        let one = edit(0, 3, 6);
        let doc = json!({"textDocument":{"uri":uri,"version":null},"edits":[one]});
        let apply = |result: Value| replacement(&request(), SOURCE, uri, &result);
        assert_eq!(
            apply(json!({"documentChanges":[doc]})).unwrap(),
            "😀 next\r\nold();\r\n"
        );
        for result in [
            json!({"changes":{"file:///other.ts":[one]}}),
            json!({"changes":{(uri):[one],"file:///other.ts":[one]}}),
            json!({"changes":{(uri):[one]},"documentChanges":[doc]}),
            json!({"documentChanges":[doc, {"kind":"delete","uri":uri}]}),
            json!({"documentChanges":[doc,doc]}),
            json!({"documentChanges":[{"textDocument":{"uri":uri,"version":2},"edits":[one]}]}),
            json!({"changes":{(uri):[one]},"command":"never"}),
            json!({"changes":{(uri):[one,one]}}),
            json!({"changes":{(uri):[one,edit(0,1,2)]}}),
            json!({"changes":{(uri):[one,edit(1,0,0)]}}),
            json!({"changes":{(uri):[one,edit(1,0,99)]}}),
            json!({"changes":{(uri):[edit(0,3,5)]}}),
            json!({"changes":{(uri):[edit(1,0,3)]}}),
            json!({"changes":{(uri):[{"range":one["range"],"newText":"other"}]}}),
            json!({"changes":{(uri):vec![one;limits::get().tools.max_results.value+1]}}),
        ] {
            assert!(apply(result).is_none());
        }
    }
}
