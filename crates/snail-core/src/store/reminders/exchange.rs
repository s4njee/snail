//! Receipt-based imports and sync bindings. Remote identity is kept outside the reminder table.

use std::collections::{HashMap, HashSet};

use crate::reminder_sync::{
    ImportPlan, ProviderKind, RemoteTask, TaskFields, TaskList, TaskProvider,
};
use anyhow::{Context as _, ensure};

use super::*;

#[derive(Debug, Default)]
pub struct ImportedReminders {
    pub added: usize,
    pub existed: usize,
    pub skipped: usize,
    pub unparsed_dates: usize,
}

#[derive(Clone, Debug)]
pub struct LinkedTaskList {
    pub id: i64,
    pub account_id: i64,
    pub project_id: i64,
    pub remote_id: String,
    pub name: String,
    pub enabled: bool,
    pub last_sync: Option<i64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct TaskConflict {
    pub list_id: i64,
    pub reminder_id: i64,
    pub title: String,
    pub message: String,
    pub uncertain_create: bool,
}

#[derive(Clone)]
struct Link {
    local: i64,
    uid: String,
    remote: Option<String>,
    baseline: Option<TaskFields>,
    resolution: Option<String>,
    creating: bool,
}

fn create_project(conn: &Connection, title: &str, now: i64) -> Result<i64> {
    conn.execute(
        "INSERT INTO project (name, sort_order, created_at)
        SELECT ?1,coalesce(max(sort_order),0)+1,?2 FROM project",
        params![title.trim(), now],
    )?;
    Ok(conn.last_insert_rowid())
}

fn append_task(
    conn: &Connection,
    fields: &TaskFields,
    project: Option<i64>,
    section: Option<i64>,
    parent: Option<i64>,
    now: i64,
) -> Result<i64> {
    let id = insert_reminder_at(
        conn,
        &NewReminder {
            title: if fields.title.trim().is_empty() {
                "Untitled reminder".into()
            } else {
                fields.title.clone()
            },
            notes: fields.notes.clone(),
            priority: fields.priority,
            labels: fields.labels.clone(),
            due: fields.due.clone(),
            start: fields.start.clone(),
            repeat: fields.repeat.clone(),
            alerts: fields.alerts.clone(),
            absolute_alerts: fields.absolute_alerts.clone(),
            project_id: project,
            section_id: section,
            parent_id: parent,
            ..Default::default()
        },
        now,
    )?;
    if let Some(at) = fields.completed_at {
        let reminder = read_one(conn, id)?.context("New reminder was not saved")?;
        set_remote_completion(conn, &reminder, Some(at))?;
    }
    Ok(id)
}

fn set_remote_completion(conn: &Connection, reminder: &Reminder, at: Option<i64>) -> Result<()> {
    if at.is_some() && reminder.completed_at.is_none() {
        write_completion(
            conn,
            &ReminderCompletion {
                id: allocate_id(conn, "reminder_completion_last_id")?,
                reminder_id: reminder.id,
                title: reminder.title.clone(),
                notes: reminder.notes.clone(),
                due: reminder.due.clone(),
                scheduled: reminder.recurrence.scheduled,
                occurrence: reminder.recurrence.index,
                completed_at: at.unwrap(),
                final_occurrence: true,
            },
        )?;
    } else if at.is_none() && reminder.completed_at.is_some() {
        conn.execute(
            "DELETE FROM reminder_completion WHERE reminder_id=?1 AND final=1",
            [reminder.id],
        )?;
    }
    conn.execute(
        "UPDATE reminder_item SET completed_at=?2 WHERE id=?1",
        params![reminder.id, at],
    )?;
    Ok(())
}

fn read_one(conn: &Connection, id: i64) -> Result<Option<Reminder>> {
    let mut reminder = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM reminder_item r WHERE r.id=?1"),
            [id],
            reminder_row,
        )
        .optional()?;
    if let Some(r) = reminder.as_mut() {
        load_labels(conn, std::slice::from_mut(r))?;
    }
    Ok(reminder)
}

impl Store {
    pub fn import_reminders(&self, plan: &ImportPlan, now: i64) -> Result<ImportedReminders> {
        self.transaction(|tx| {
            let mut report=ImportedReminders {skipped:plan.skipped,unparsed_dates:plan.unparsed_dates,..Default::default()};
            for project in &plan.projects {
                let project_id=if project.inbox {
                    None
                }else{
                    let existing=tx.query_row("SELECT project_id FROM reminder_import_project WHERE source_key=?1",[&project.key],|row|row.get(0)).optional()?;
                    Some(match existing {
                        Some(id)=>id,
                        None=>{
                            let id=create_project(tx,&project.name,now)?;
                            tx.execute("INSERT INTO reminder_import_project VALUES (?1,?2)",params![project.key,id])?;
                            id
                        }
                    })
                };
                let mut sections=HashMap::new();
                if let Some(project_id)=project_id{
                    for section in &project.sections {
                        let id=tx.query_row("SELECT id FROM section WHERE project_id=?1 AND name=?2 LIMIT 1",params![project_id,section],|r|r.get(0)).optional()?;
                        let id=match id{
                            Some(id)=>id,
                            None=>{
                                let id:i64=tx.query_row("UPDATE meta SET value=CAST(value AS INTEGER)+1 WHERE key='reminder_section_last_id' RETURNING CAST(value AS INTEGER)",[],|row|row.get(0))?;
                                tx.execute("INSERT INTO section (id,project_id,name,sort_order) SELECT ?3,?1,?2,coalesce(max(sort_order),0)+1 FROM section WHERE project_id=?1",params![project_id,section,id])?;
                                id
                            }
                        };
                        sections.insert(section,id);
                    }
                }
                let mut rows=HashMap::<String,i64>::new();
                let mut inserted=HashSet::new();
                for task in &project.tasks{
                    let existed=tx.query_row("SELECT reminder_id FROM reminder_import_task WHERE source_key=?1",[&task.key],|row|row.get(0)).optional()?;
                    let id=match existed {
                        Some(id)=>{report.existed+=1;id}
                        None=>{
                            let section=task.section.as_ref().and_then(|key|sections.get(key).copied());
                            let id=append_task(tx,&task.fields,project_id,section,None,now)?;
                            tx.execute("INSERT INTO reminder_import_task VALUES (?1,?2)",params![task.key,id])?;
                            inserted.insert(id);
                            report.added+=1;
                            id
                        }
                    };
                    rows.insert(task.key.clone(),id);
                }
                // Attach children only after all receipts exist. Don't recategorize items the
                // user may have moved on a previous import.
                let captured:HashMap<_,_>=project.tasks.iter().map(|item|(item.key.as_str(),item.parent.as_deref())).collect();
                for task in &project.tasks {
                    let id=rows[&task.key];
                    if !inserted.contains(&id) {continue;}
                    let Some(parent)=task.parent.as_deref() else {continue};
                    if parent==task.key{continue;}
                    let mut root=parent;
                    let mut seen=HashSet::from([task.key.as_str()]);
                    loop {
                        if !seen.insert(root){root="";break;}
                        match captured.get(root).copied().flatten(){
                            Some(ancestor) if rows.contains_key(ancestor)=>root=ancestor,
                            _=>break
                        }
                    }
                    if let Some(parent)=rows.get(root) {
                        tx.execute("UPDATE reminder_item SET parent_id=?2, section_id=
                            (SELECT section_id FROM reminder_item WHERE id=?2)
                            WHERE id=?1 AND created_at=?3 AND project_id IS
                              (SELECT project_id FROM reminder_item WHERE id=?2)",params![id,parent,now])?;
                    }
                }
            }
            Ok(report)
        })
    }

    pub fn bind_task_list(
        &self,
        account_id: i64,
        project_id: Option<i64>,
        list: &TaskList,
        now: i64,
    ) -> Result<i64> {
        self.transaction(|tx|{
            let kind:String=tx.query_row("SELECT kind FROM account WHERE id=?1",[account_id],|row|row.get(0))?;
            ensure!(matches!(kind.as_str(),"gmail"|"caldav"),"That account does not support reminder sync.");
            let existing=tx.query_row("SELECT id,project_id FROM reminder_sync_list WHERE account_id=?1 AND remote_id=?2",
                params![account_id,list.id],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?))).optional()?;
            if let Some((id,already))=existing {
                ensure!(project_id.is_none_or(|id|id==already),"This task list already has a linked project.");
                tx.execute("UPDATE reminder_sync_list SET enabled=1,error=NULL WHERE id=?1",[id])?;
                return Ok(id);
            }
            let project=match project_id{
                Some(project)=>project,
                None=>create_project(tx,&list.name,now)?,
            };
            tx.execute("INSERT INTO reminder_sync_list (account_id,project_id,remote_id,name) VALUES (?1,?2,?3,?4)",
                params![account_id,project,list.id,list.name])?;
            Ok(tx.last_insert_rowid())
        })
    }

    pub fn task_lists_linked(&self) -> Result<Vec<LinkedTaskList>> {
        self.with_db(|conn|{
            let mut stmt=conn.prepare("SELECT s.id,s.account_id,s.project_id,s.remote_id,p.name,s.enabled,s.last_sync,s.error
                FROM reminder_sync_list s JOIN project p ON p.id=s.project_id ORDER BY s.id")?;
            Ok(stmt.query_map([],|row|Ok(LinkedTaskList{
                id:row.get(0)?,account_id:row.get(1)?,project_id:row.get(2)?,remote_id:row.get(3)?,
                name:row.get(4)?,enabled:row.get(5)?,last_sync:row.get(6)?,error:row.get(7)?
            }))?.collect::<rusqlite::Result<_>>()?)
        })
    }
    pub fn enable_task_list(&self, id: i64, enabled: bool) -> Result<()> {
        self.with_db(|conn| {
            conn.execute(
                "UPDATE reminder_sync_list SET enabled=?2,error=NULL WHERE id=?1",
                params![id, enabled],
            )?;
            Ok(())
        })
    }
    pub fn task_list_result(&self, id: i64, when: i64, error: Option<&str>) -> Result<()> {
        self.with_db(|conn|{conn.execute("UPDATE reminder_sync_list SET last_sync=CASE WHEN ?3 IS NULL THEN ?2 ELSE last_sync END,error=?3 WHERE id=?1",params![id,when,error])?;Ok(())})
    }
    pub fn task_sync_conflicts(&self) -> Result<Vec<TaskConflict>> {
        self.with_db(|conn|{
            let mut stmt=conn.prepare("SELECT t.list_id,t.reminder_id,coalesce(r.title,json_extract(t.baseline_json,'$.title'),'Deleted reminder'), t.conflict, t.creating
                FROM reminder_sync_link t LEFT JOIN reminder_item r ON r.id=t.reminder_id WHERE t.conflict IS NOT NULL")?;
            Ok(stmt.query_map([],|row|Ok(TaskConflict{list_id:row.get(0)?,reminder_id:row.get(1)?,title:row.get(2)?,message:row.get(3)?,uncertain_create:row.get(4)?}))?
                .collect::<rusqlite::Result<_>>()?)
        })
    }
    pub fn resolve_task_sync(&self, list: i64, reminder: i64, use_local: bool) -> Result<()> {
        self.with_db(|conn|{
            conn.execute("UPDATE reminder_sync_link SET resolution=?3,
                creating=CASE WHEN ?3='local' THEN 0 ELSE creating END WHERE list_id=?1 AND reminder_id=?2 AND conflict IS NOT NULL",
                params![list,reminder,if use_local{"local"}else{"remote"}])?;
            Ok(())
        })
    }
}

fn fields(reminder: &Reminder, parent: Option<String>, provider: ProviderKind) -> TaskFields {
    let mut fields = TaskFields {
        title: reminder.title.clone(),
        notes: reminder.notes.clone(),
        due: reminder.due.clone(),
        completed_at: reminder.completed_at,
        parent,
        ..Default::default()
    };
    if provider == ProviderKind::Google {
        fields.due = fields.due.map(|due| Due::on(due.date));
    } else {
        fields.start = reminder.start.clone();
        fields.priority = (reminder.priority != PRIORITY_NONE).then_some(reminder.priority);
        fields.labels = reminder.labels.clone();
        fields.repeat = reminder
            .repeat
            .clone()
            .filter(|repeat| !repeat.from_completion);
        fields.alerts = reminder.alerts.clone();
        fields.absolute_alerts = reminder.absolute_alerts.clone();
    }
    canonical(fields)
}

fn has_local_details(reminder: &Reminder, kind: ProviderKind) -> bool {
    reminder.section_id.is_some()
        || reminder.duration_minutes.is_some()
        || reminder.deadline.is_some()
        || reminder.message_id.is_some()
        || reminder.message_key.is_some()
        || reminder.event_id.is_some()
        || reminder
            .repeat
            .as_ref()
            .is_some_and(|repeat| repeat.from_completion)
        || (kind == ProviderKind::Google
            && (reminder.priority != PRIORITY_NONE
                || !reminder.labels.is_empty()
                || reminder.start.is_some()
                || reminder
                    .due
                    .as_ref()
                    .is_some_and(|due| due.minute.is_some())
                || reminder.repeat.is_some()
                || !reminder.alerts.is_empty()
                || !reminder.absolute_alerts.is_empty()))
}

fn canonical(mut fields: TaskFields) -> TaskFields {
    fields.title = fields.title.trim().into();
    fields.notes = fields.notes.filter(|note| !note.is_empty());
    for date in [&mut fields.due, &mut fields.start].into_iter().flatten() {
        if date.tz.as_deref() == Some("UTC") {
            date.tz = Some("Etc/UTC".into());
        }
        if date.minute.is_none() {
            date.tz = None;
        }
    }
    fields.priority = fields.priority.filter(|p| *p != PRIORITY_NONE);
    fields.labels.sort();
    fields.labels.dedup();
    fields.alerts.sort_unstable();
    fields.alerts.dedup();
    fields.absolute_alerts.sort_unstable();
    fields.absolute_alerts.dedup();
    fields
}

fn load_links(conn: &Connection, list: i64) -> Result<Vec<Link>> {
    let mut stmt = conn.prepare(
        "SELECT reminder_id,uid,remote_id,baseline_json,resolution,creating
        FROM reminder_sync_link WHERE list_id=?1",
    )?;
    let rows = stmt
        .query_map([list], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(local, uid, remote, baseline, resolution, creating)| {
            Ok(Link {
                local,
                uid,
                remote,
                baseline: baseline
                    .map(|json| serde_json::from_str(&json))
                    .transpose()?,
                resolution,
                creating,
            })
        })
        .collect()
}

fn live_link(conn: &Connection, list: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT enabled FROM reminder_sync_list WHERE id=?1",
            [list],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn remote_key<'a>(task: &'a RemoteTask, provider: ProviderKind) -> &'a str {
    match provider {
        ProviderKind::CalDav => &task.uid,
        ProviderKind::Google => &task.id,
    }
}

fn remember(conn: &Connection, list: i64, id: i64, task: &RemoteTask) -> Result<()> {
    conn.execute("INSERT INTO reminder_sync_link(list_id,reminder_id,uid,remote_id,etag,baseline_json)
        VALUES (?1,?2,?3,?4,?5,?6) ON CONFLICT (list_id,reminder_id)
        DO UPDATE SET remote_id=excluded.remote_id,etag=excluded.etag,baseline_json=excluded.baseline_json,creating=0,conflict=NULL,resolution=NULL",
        params![list,id,task.uid,task.id,task.etag,serde_json::to_string(&canonical(task.fields.clone()))?])?;
    Ok(())
}

fn conflict(conn: &Connection, list: i64, id: i64, message: &str) -> Result<()> {
    conn.execute("UPDATE reminder_sync_link SET conflict=?3,resolution=NULL WHERE list_id=?1 AND reminder_id=?2",
        params![list,id,message])?;
    Ok(())
}

fn forget(conn: &Connection, list: i64, id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM reminder_sync_link WHERE list_id=?1 AND reminder_id=?2",
        params![list, id],
    )?;
    Ok(())
}

fn local_parent(
    conn: &Connection,
    list: i64,
    key: Option<&str>,
    provider: ProviderKind,
) -> Result<Option<i64>> {
    let Some(key) = key else {
        return Ok(None);
    };
    let column = match provider {
        ProviderKind::CalDav => "t.uid",
        ProviderKind::Google => "t.remote_id",
    };
    Ok(conn
        .query_row(
            &format!(
                "SELECT coalesce(r.parent_id,r.id) FROM reminder_sync_link t
        JOIN reminder_item r ON r.id=t.reminder_id
        JOIN reminder_sync_list l ON l.id=t.list_id AND l.project_id=r.project_id
        WHERE t.list_id=?1 AND {column}=?2"
            ),
            params![list, key],
            |row| row.get(0),
        )
        .optional()?)
}

fn parent_key(
    conn: &Connection,
    list: i64,
    parent: Option<i64>,
    provider: ProviderKind,
) -> Result<Option<String>> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    let column = match provider {
        ProviderKind::CalDav => "uid",
        ProviderKind::Google => "remote_id",
    };
    Ok(conn.query_row(&format!("SELECT {column} FROM reminder_sync_link WHERE list_id=?1 AND reminder_id=?2 AND remote_id IS NOT NULL"),
        params![list,parent],|row|row.get(0)).optional()?.flatten())
}

fn pull(
    conn: &Connection,
    list: &LinkedTaskList,
    local: &Reminder,
    task: &RemoteTask,
    provider: ProviderKind,
) -> Result<()> {
    let new = canonical(task.fields.clone());
    let mut reminder = local.clone();
    reminder.title = new.title;
    reminder.notes = new.notes;
    reminder.parent_id = local_parent(conn, list.id, new.parent.as_deref(), provider)?
        .filter(|id| *id != reminder.id);
    // In Google only the civil date is synced. Preserve local time & zone on remote date changes.
    reminder.due = if provider == ProviderKind::Google {
        new.due.map(|due| Due {
            date: due.date,
            minute: local.due.as_ref().and_then(|d| d.minute),
            tz: local.due.as_ref().and_then(|d| d.tz.clone()),
        })
    } else {
        reminder.priority = new.priority.unwrap_or(PRIORITY_NONE);
        reminder.labels = new.labels;
        reminder.alerts = new.alerts;
        reminder.absolute_alerts = new.absolute_alerts;
        if !local.repeat.as_ref().is_some_and(|r| r.from_completion) || new.repeat.is_some() {
            reminder.repeat = new.repeat;
        }
        reminder.start = new.start;
        new.due
    };
    if reminder.repeat != local.repeat
        || (reminder.repeat.is_some() && reminder.recurrence.anchor.is_none())
    {
        reminder.recurrence =
            RecurrencePosition::starting(reminder.repeat.as_ref().and(reminder.due.as_ref()));
    } else if reminder.repeat.is_some() && reminder.due != local.due {
        reminder.recurrence.minute = reminder.due.as_ref().and_then(|due| due.minute);
        reminder.recurrence.timezone = reminder.due.as_ref().and_then(|due| due.tz.clone());
    }
    write_reminder(conn, &reminder)?;
    if let Some(at) = new.completed_at
        && reminder.repeat.is_some()
        && !reminder.is_done()
        && provider == ProviderKind::Google
    {
        let today = chrono::DateTime::from_timestamp(at, 0)
            .map(|date| date.date_naive())
            .or_else(|| reminder.due.as_ref().map(|due| due.date))
            .unwrap_or_default();
        complete(conn, &reminder, at, today)?;
    } else {
        set_remote_completion(conn, &reminder, new.completed_at)?;
    }
    remember(conn, list.id, local.id, task)
}

impl Store {
    /// Merge against the last acknowledged version, not against the most recent pull. Local edits
    /// made while a network operation is in flight are considered on the next pass.
    pub fn sync_task_list(
        &self,
        list: &LinkedTaskList,
        provider: &dyn TaskProvider,
        now: i64,
    ) -> Result<()> {
        if !self.with_db(|conn| live_link(conn, list.id))? {
            return Ok(());
        }
        let kind = provider.kind();
        let remote = provider.tasks(&list.remote_id)?;
        let mut by_key = HashMap::new();
        let mut by_id = HashMap::new();
        for task in &remote {
            ensure!(
                by_key.insert(remote_key(task, kind), task).is_none()
                    && by_id.insert(task.id.as_str(), task).is_none(),
                "The task list returned duplicate task identities."
            );
        }
        // Import new server tasks before merging pending local edits, and parents before their
        // children. Snail shows one level. An unrepresented remote parent is preserved on push.
        self.transaction(|tx|{
            if !live_link(tx,list.id)? {return Ok(())};
            let mut known=load_links(tx,list.id)?.iter().filter_map(|link|match kind{
                ProviderKind::CalDav=>Some(link.uid.clone()),ProviderKind::Google=>link.remote.clone()
            }).collect::<HashSet<_>>();
            let mut pending=remote.iter().filter(|task|!known.contains(remote_key(task,kind))).collect::<Vec<_>>();
            while !pending.is_empty(){
                let previous=pending.len();
                let mut rest=Vec::new();
                for task in pending {
                    if task.fields.parent.as_deref().is_some_and(|parent|
                        by_key.contains_key(parent) && !known.contains(parent)) {
                        rest.push(task);
                        continue;
                    }
                    let parent=local_parent(tx,list.id,task.fields.parent.as_deref(),kind)?;
                    let local=append_task(tx,&task.fields,Some(list.project_id),None,parent,now)?;
                    remember(tx,list.id,local,task)?;
                    known.insert(remote_key(task,kind).to_string());
                }
                if rest.len()==previous {
                    // Don't invent parent pointers for cycles from another client.
                    for task in rest {
                        let local=append_task(tx,&task.fields,Some(list.project_id),None,None,now)?;
                        remember(tx,list.id,local,task)?;
                    }
                    break;
                }
                pending=rest;
            }
            let rows=self_project_items(tx,list.project_id)?;
            for item in &rows {
                let uid=format!("{}@snail.local",rand::random::<u128>());
                tx.execute("INSERT OR IGNORE INTO reminder_sync_link (list_id,reminder_id,uid) VALUES (?1,?2,?3)",params![list.id,item.id,uid])?;
            }
            Ok(())
        })?;
        let mut links = self.with_db(|conn| load_links(conn, list.id))?;
        // Parent first on creation, children first on removal, as provider lists may cascade.
        links.sort_by_cached_key(|link| {
            self.with_db(|conn| {
                let local = read_one(conn, link.local)?;
                Ok(match local {
                    Some(local) if local.project_id == Some(list.project_id) => {
                        (0, local.parent_id.is_some())
                    }
                    _ => (
                        1,
                        link.baseline
                            .as_ref()
                            .is_none_or(|base| base.parent.is_none()),
                    ),
                })
            })
            .unwrap_or((1, true))
        });
        let mut first_error = None;
        for link in &links {
            if !self.with_db(|conn| live_link(conn, list.id))? {
                break;
            }
            let task = match kind {
                ProviderKind::CalDav => by_key.get(link.uid.as_str()).copied(),
                ProviderKind::Google => {
                    link.remote.as_deref().and_then(|id| by_id.get(id)).copied()
                }
            };
            if let Err(error) = self.merge_task(list, provider, link, task, now) {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn merge_task(
        &self,
        list: &LinkedTaskList,
        provider: &dyn TaskProvider,
        link: &Link,
        task: Option<&RemoteTask>,
        now: i64,
    ) -> Result<()> {
        let kind = provider.kind();
        let (local, projection) = self.with_db(|conn| {
            let local =
                read_one(conn, link.local)?.filter(|r| r.project_id == Some(list.project_id));
            let projection = if let Some(local) = &local {
                let mut parent = parent_key(conn, list.id, local.parent_id, kind)?;
                // A remote tree deeper than Snail's one visible level stays intact unless the
                // user chooses a different local parent.
                if let Some(original) = link.baseline.as_ref().and_then(|f| f.parent.as_deref())
                    && local_parent(conn, list.id, Some(original), kind)? == local.parent_id
                {
                    parent = Some(original.to_string());
                }
                if local.parent_id.is_some() && parent.is_none() && link.baseline.is_none() {
                    return Ok((None, None)); // parent creation has not succeeded yet
                }
                Some(fields(local, parent, kind))
            } else {
                None
            };
            Ok((local, projection))
        })?;
        if local.is_none() && projection.is_none() && link.remote.is_none() && !link.creating {
            // Distinguish a missing/moved local row from a child waiting for its parent.
            if self
                .reminder(link.local)?
                .is_some_and(|r| r.project_id == Some(list.project_id))
            {
                return Ok(());
            }
        }
        let server = task.map(|task| canonical(task.fields.clone()));
        let baseline = link.baseline.as_ref();
        let local_choice = link.resolution.as_deref() == Some("local");
        let remote_choice = link.resolution.as_deref() == Some("remote");
        let local_changed = projection.as_ref() != baseline;
        let remote_changed = server.as_ref() != baseline;
        if link.creating && task.is_none() && kind == ProviderKind::Google && !local_choice {
            return self.transaction(|tx| {
                if remote_choice{
                    if let Some(local)=&local{
                        tx.execute("UPDATE reminder_item SET project_id=NULL, section_id=NULL, parent_id=NULL WHERE id=?1 AND project_id=?2",params![local.id,list.project_id])?;
                    }
                    forget(tx,list.id,link.local)?;
                }else{
                    conflict(tx,list.id,link.local,"Google did not confirm creation. Check the Google list before retrying; keeping it in Snail moves the reminder to Inbox.")?;
                }
                Ok(())
            });
        }
        if projection == server {
            return self.transaction(|tx| match task {
                Some(task) => remember(tx, list.id, link.local, task),
                None => forget(tx, list.id, link.local),
            });
        }
        if !local_choice
            && !remote_choice
            && baseline.is_some()
            && task.is_none()
            && local
                .as_ref()
                .is_some_and(|reminder| has_local_details(reminder, kind))
        {
            return self.with_db(|conn|conflict(conn,list.id,link.local,
                "The server removed this reminder. It has local-only details, so Snail kept it until you choose a version."));
        }
        if !local_choice && !remote_choice && local_changed && remote_changed {
            return self.with_db(|conn|conflict(conn,list.id,link.local,"Snail and the server both changed this reminder. Neither version was overwritten."));
        }
        if remote_choice || (!local_changed && remote_changed) {
            return self.transaction(|tx| {
                if !live_link(tx, list.id)?
                    || read_one(tx, link.local)?.filter(|r| r.project_id == Some(list.project_id))
                        != local
                {
                    return Ok(());
                }
                match (task, &local) {
                    (Some(task), Some(local)) => pull(tx, list, local, task, kind),
                    (Some(task), None) => {
                        // The local row was deleted or moved. Restore the remote copy safely.
                        let parent =
                            local_parent(tx, list.id, task.fields.parent.as_deref(), kind)?;
                        let id = append_task(
                            tx,
                            &task.fields,
                            Some(list.project_id),
                            None,
                            parent,
                            now,
                        )?;
                        forget(tx, list.id, link.local)?;
                        remember(tx, list.id, id, task)
                    }
                    (None, _) => {
                        // A provider may still retain or reparent the children of a deleted task.
                        // Never cascade local deletes into those children on the server's behalf.
                        tx.execute(
                            "UPDATE reminder_item SET parent_id=NULL WHERE parent_id=?1",
                            [link.local],
                        )?;
                        tx.execute(
                            "DELETE FROM reminder_item WHERE id=?1 AND project_id=?2",
                            params![link.local, list.project_id],
                        )?;
                        forget(tx, list.id, link.local)
                    }
                }
            });
        }
        if task.is_some_and(|task| task.read_only) {
            return self.with_db(|conn| {
                conflict(
                    conn,
                    list.id,
                    link.local,
                    "Google assigned this task from another app. Snail cannot write it back.",
                )
            });
        }
        if let Some(projection) = projection {
            if task.is_none() && kind == ProviderKind::Google {
                self.with_db(|conn|{conn.execute("UPDATE reminder_sync_link SET creating=1,resolution=NULL WHERE list_id=?1 AND reminder_id=?2",params![list.id,link.local])?;Ok(())})?;
            }
            match provider.save(&list.remote_id, &link.uid, &projection, task) {
                Ok(task) => self.transaction(|tx| remember(tx, list.id, link.local, &task)),
                Err(error) => {
                    // A 412 leaves the prior baseline intact. The next pass will surface the
                    // conflict; it never blindly replays the write against a newer ETag.
                    if task.is_none() && kind == ProviderKind::Google {
                        self.with_db(|conn|conflict(conn,list.id,link.local,"Google did not confirm creation. Check the Google list before retrying; keeping it in Snail moves the reminder to Inbox."))?;
                    }
                    Err(error)
                }
            }
        } else if let Some(task) = task {
            provider.delete(&list.remote_id, task)?;
            self.transaction(|tx| forget(tx, list.id, link.local))
        } else {
            Ok(())
        }
    }
}

fn self_project_items(conn: &Connection, project: i64) -> Result<Vec<Reminder>> {
    let mut query = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM reminder_item r WHERE r.project_id=?1 ORDER BY r.sort_order,r.id"
    ))?;
    Ok(query
        .query_map([project], reminder_row)?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reminder_sync::ImportTask;
    use std::cell::RefCell;

    #[derive(Default)]
    struct Provider {
        tasks: RefCell<Vec<RemoteTask>>,
        writes: RefCell<Vec<TaskFields>>,
        rejects_new: bool,
    }
    impl TaskProvider for Provider {
        fn kind(&self) -> ProviderKind {
            ProviderKind::Google
        }
        fn lists(&self) -> Result<Vec<TaskList>> {
            Ok(vec![])
        }
        fn tasks(&self, _: &str) -> Result<Vec<RemoteTask>> {
            Ok(self.tasks.borrow().clone())
        }
        fn save(
            &self,
            _: &str,
            uid: &str,
            fields: &TaskFields,
            current: Option<&RemoteTask>,
        ) -> Result<RemoteTask> {
            self.writes.borrow_mut().push(fields.clone());
            if self.rejects_new && current.is_none() {
                anyhow::bail!("Connection lost")
            }
            let prior = current.map(|task| task.id.as_str()).unwrap_or(uid);
            let task = RemoteTask {
                id: prior.into(),
                uid: prior.into(),
                etag: Some("updated".into()),
                raw: None,
                read_only: false,
                fields: fields.clone(),
            };
            let mut tasks = self.tasks.borrow_mut();
            tasks.retain(|remote| remote.id != prior);
            tasks.push(task.clone());
            Ok(task)
        }
        fn delete(&self, _: &str, current: &RemoteTask) -> Result<()> {
            self.tasks.borrow_mut().retain(|task| task.id != current.id);
            Ok(())
        }
    }
    fn day(n: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, n).unwrap()
    }
    fn bind(store: &Store) -> LinkedTaskList {
        let account = store
            .insert_account("gmail", "example@fixture.test", None, 0)
            .unwrap();
        store
            .bind_task_list(
                account,
                None,
                &TaskList {
                    id: "list".into(),
                    name: "Work".into(),
                },
                1,
            )
            .unwrap();
        store.task_lists_linked().unwrap().pop().unwrap()
    }

    #[test]
    fn google_projection_does_not_lose_local_fields_and_both_edits_require_a_choice() {
        let store = Store::open_in_memory().unwrap();
        let list = bind(&store);
        let untouched = store
            .insert_reminder(
                &NewReminder {
                    title: "Private inbox item".into(),
                    ..Default::default()
                },
                5,
            )
            .unwrap();
        let parent = store
            .insert_reminder(
                &NewReminder {
                    title: "Parent".into(),
                    project_id: Some(list.project_id),
                    ..Default::default()
                },
                5,
            )
            .unwrap();
        let local = store
            .insert_reminder(
                &NewReminder {
                    title: "Call Pat".into(),
                    due: Some(Due {
                        date: day(5),
                        minute: Some(135),
                        tz: Some("America/Chicago".into()),
                    }),
                    start: Some(Due::on(day(4))),
                    parent_id: Some(parent),
                    labels: vec!["private".into()],
                    priority: Some(1),
                    duration_minutes: Some(60),
                    ..Default::default()
                },
                5,
            )
            .unwrap();
        let provider = Provider::default();
        store.sync_task_list(&list, &provider, 6).unwrap();
        assert_eq!(provider.writes.borrow().len(), 2);
        assert_eq!(provider.writes.borrow()[1].due, Some(Due::on(day(5))));
        assert_eq!(provider.writes.borrow()[1].start, None);
        assert!(provider.writes.borrow()[1].labels.is_empty());
        assert!(provider.writes.borrow()[1].parent.is_some());
        provider.tasks.borrow_mut()[1].fields.due = Some(Due::on(day(6)));
        store.sync_task_list(&list, &provider, 7).unwrap();
        let mut edited = store.reminder(local).unwrap().unwrap();
        assert_eq!(edited.due.as_ref().unwrap().date, day(6));
        assert_eq!(edited.due.as_ref().unwrap().minute, Some(135));
        assert_eq!(edited.start, Some(Due::on(day(4))));
        assert_eq!(edited.duration_minutes, Some(60));
        assert_eq!(edited.labels, ["private"]);
        assert_eq!(edited.priority, 1);
        assert_eq!(edited.parent_id, Some(parent));
        edited.title = "Changed locally".into();
        store.update_reminder(&edited).unwrap();
        provider.tasks.borrow_mut()[1].fields.title = "Changed remotely".into();
        store.sync_task_list(&list, &provider, 8).unwrap();
        let conflicts = store.task_sync_conflicts().unwrap();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].reminder_id, local);
        assert_eq!(
            store.reminder(local).unwrap().unwrap().title,
            "Changed locally"
        );
        store.resolve_task_sync(list.id, local, false).unwrap();
        store.sync_task_list(&list, &provider, 9).unwrap();
        assert_eq!(
            store.reminder(local).unwrap().unwrap().title,
            "Changed remotely"
        );
        assert!(store.task_sync_conflicts().unwrap().is_empty());
        assert_eq!(
            store.reminder(untouched).unwrap().unwrap().title,
            "Private inbox item"
        );
        store.enable_task_list(list.id, false).unwrap();
        provider.tasks.borrow_mut().remove(1);
        store.sync_task_list(&list, &provider, 10).unwrap();
        assert!(store.reminder(local).unwrap().is_some());
        store.enable_task_list(list.id, true).unwrap();
        store.sync_task_list(&list, &provider, 11).unwrap();
        assert!(
            store.task_sync_conflicts().unwrap()[0]
                .message
                .contains("local-only")
        );
        assert!(store.reminder(local).unwrap().is_some());
        store.resolve_task_sync(list.id, local, false).unwrap();
        store.sync_task_list(&list, &provider, 12).unwrap();
        assert!(store.reminder(local).unwrap().is_none());
    }

    #[test]
    fn uncertain_google_create_needs_a_choice_instead_of_reposting() {
        let store = Store::open_in_memory().unwrap();
        let list = bind(&store);
        let id = store
            .insert_reminder(
                &NewReminder {
                    title: "One task".into(),
                    project_id: Some(list.project_id),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        let provider = Provider {
            rejects_new: true,
            ..Default::default()
        };
        assert!(store.sync_task_list(&list, &provider, 2).is_err());
        store.sync_task_list(&list, &provider, 3).unwrap();
        assert_eq!(provider.writes.borrow().len(), 1);
        assert!(store.task_sync_conflicts().unwrap()[0].uncertain_create);
        store.resolve_task_sync(list.id, id, false).unwrap();
        store.sync_task_list(&list, &provider, 4).unwrap();
        assert_eq!(store.reminder(id).unwrap().unwrap().project_id, None);
        assert!(store.task_sync_conflicts().unwrap().is_empty());
    }

    #[test]
    fn imports_are_atomic_repeatable_and_attach_children_even_if_listed_first() {
        let store = Store::open_in_memory().unwrap();
        let make = |key: &str, parent: Option<&str>| ImportTask {
            key: key.into(),
            parent: parent.map(str::to_string),
            section: Some("Prep".into()),
            fields: TaskFields {
                title: key.into(),
                start: Some(Due::on(day(5))),
                ..Default::default()
            },
        };
        let plan = ImportPlan {
            projects: vec![crate::reminder_sync::ImportProject {
                key: "project".into(),
                name: "Imported".into(),
                inbox: false,
                sections: vec!["Prep".into()],
                tasks: vec![make("child", Some("parent")), make("parent", None)],
            }],
            ..Default::default()
        };
        assert_eq!(store.import_reminders(&plan, 1).unwrap().added, 2);
        assert_eq!(store.import_reminders(&plan, 2).unwrap().existed, 2);
        assert_eq!(store.projects(false).unwrap().len(), 1);
        let items = store.reminders(&ReminderList::All, true).unwrap();
        let child = items.iter().find(|r| r.title == "child").unwrap();
        let parent = items.iter().find(|r| r.title == "parent").unwrap();
        assert_eq!(child.parent_id, Some(parent.id));
        assert!(parent.section_id.is_some());
        assert_eq!(parent.start, Some(Due::on(day(5))));
    }
}
