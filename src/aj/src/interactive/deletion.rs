//! Both the thread browser and the command palette delete by captured address.
//! The selected row may have changed by the time the preview arrives.
use super::*;
use crate::overlay::{OverlayPlacement, close_all, close_top};
use crate::settings_ui::push_window;
use crate::text::one_line;
use vaxis::vxfw::SelectItem;

#[derive(Clone)]
pub(crate) struct DeletionRequest {
    pub(crate) session: String,
    pub(crate) thread: Option<ThreadId>,
    pub(crate) confirm: Option<aj_wire::Deletion>,
}

pub(super) async fn preview(
    world: &World,
    shell: &Rc<RefCell<Shell>>,
    mut request: DeletionRequest,
) -> ActionEffect {
    let plan = match world
        .control
        .delete(&request.session, request.thread, None)
        .await
    {
        Ok(plan) => plan,
        Err(err) => {
            shell.borrow().show_toast(if err.unknown_endpoint() {
                "This host does not support deletion. Update it.".to_owned()
            } else {
                format!("Cannot delete: {}", peer_refusal(&err))
            });
            return ActionEffect::Redraw;
        }
    };
    let handles = shell.borrow().overlay_handles();
    let subject = match request.thread {
        Some(id) if plan.session_deleted => format!("last thread #{id} and its session"),
        Some(id) => format!("thread #{id}"),
        None => "entire session".to_owned(),
    };
    let counts = format!(
        "Threads: {} · Entries: {} · Sub-agents: {}",
        plan.threads, plan.entries, plan.agents
    );
    let items = vec![
        SelectItem::new("Cancel", "cancel"),
        SelectItem::new("Delete permanently", "delete").with_description(counts),
    ];
    let request_has_survivors = !plan.session_deleted;
    request.confirm = Some(plan);
    let select = Rc::new(RefCell::new(FilterableSelect::new(
        items,
        handles.chrome.select.clone(),
    )));
    let stack = Rc::clone(&handles.stack);
    let editor = Rc::clone(&handles.editor);
    let slot = Rc::clone(&handles.deletion);
    let title = format!("Delete {subject}? · {}", one_line(&request.session));
    select.borrow_mut().on_confirm = Some(Box::new(move |ctx, item| {
        if item.filter_key == "delete" {
            *slot.borrow_mut() = Some(request.clone());
            close_all(&stack, ctx, &editor);
        } else {
            close_top(&stack, ctx, &editor);
        }
    }));
    let stack = Rc::clone(&handles.stack);
    let editor = Rc::clone(&handles.editor);
    select.borrow_mut().on_cancel = Some(Box::new(move |ctx| close_top(&stack, ctx, &editor)));
    push_window(
        &handles.stack,
        &handles.chrome,
        &title,
        if request_has_survivors {
            "Cannot be undone. Shared history is kept."
        } else {
            "Cannot be undone. All threads in this session will be removed."
        }
        .to_owned(),
        to_widget_ref(Rc::clone(&select)),
        select.borrow().focus_target(),
        OverlayPlacement::Small,
    );
    ActionEffect::OpenedOverlay
}

/// Pick a destination before the irreversible operation. A fresh draft
/// creates no stored history if the deletion is subsequently refused.
async fn replacement(
    world: &World,
    session: &str,
    thread: Option<ThreadId>,
    whole: bool,
) -> Result<Option<(String, Option<ThreadId>, PendingTransition)>, String> {
    if session != world.session() || (!whole && thread != world.client().thread()) {
        return Ok(None);
    }
    let listing = world
        .control
        .sessions()
        .await
        .map_err(|err| peer_refusal(&err))?;
    let row = listing
        .sessions
        .iter()
        .find(|row| row.id == session)
        .ok_or("Session is no longer listed.")?;
    if whole {
        let session = world
            .control
            .create(row.host.clone(), None, None, None, world.launch_env.clone())
            .await
            .map_err(|err| peer_refusal(&err))?;
        return Ok(Some((
            session.clone(),
            None,
            PendingTransition::Create {
                session,
                partial: None,
            },
        )));
    }
    let survivor = row
        .threads
        .iter()
        .filter(|other| Some(other.id) != thread)
        .min_by_key(|other| other.archived)
        .ok_or("No surviving thread listed. Refresh and retry.")?;
    Ok(Some((
        session.to_owned(),
        Some(survivor.id),
        PendingTransition::Switch {
            session: session.to_owned(),
            tag: survivor.tag.clone(),
        },
    )))
}

pub(super) async fn commit(
    app: &mut AsyncApp,
    shell: &Rc<RefCell<Shell>>,
    world: &mut World,
    session: String,
    thread: Option<ThreadId>,
    confirm: &aj_wire::Deletion,
) {
    let whole = confirm.session_deleted;
    let replacement = match replacement(world, &session, thread, whole).await {
        Ok(replacement) => replacement,
        Err(reason) => {
            shell
                .borrow()
                .show_toast(format!("Cannot delete: {reason}"));
            return;
        }
    };
    if let Err(error) = world.control.delete(&session, thread, Some(confirm)).await {
        shell
            .borrow()
            .show_toast(format!("Could not delete: {}", peer_refusal(&error)));
        return;
    }
    shell.borrow().adopt_parked_branches();
    if let Some((next, id, transition)) = replacement {
        world.stream.take();
        focus_target(app, shell, world, next, id, transition).await;
    }
    let target = thread.filter(|_| !whole);
    world.directory.forget_deleted(&session, target);
    let keep = |key: &(String, Option<ThreadId>)| {
        key.0 != session || (target.is_some() && key.1 != target)
    };
    world.startup.retain(|key, _| keep(key));
    shell
        .borrow()
        .views
        .borrow_mut()
        .parked
        .retain(|key, _| keep(key));
    shell.borrow().show_toast(if whole {
        "Session deleted."
    } else {
        "Thread deleted."
    });
}
