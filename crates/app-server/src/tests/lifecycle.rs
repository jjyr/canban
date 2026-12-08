use super::*;

#[test]
fn migration_only_clears_the_automatic_exit_gate_and_keeps_explicit_task_gates() {
    let (_dir, app, _project, card) = setup();
    app.call(
        "card.move",
        json!({"view":"full","card_id":card.id,"revision":1,"stage":"develop"}),
    )
    .unwrap();
    let request = app.snapshot().unwrap().terminals[0].clone();
    let mut entry = admit(&app, &request);
    {
        let run = entry.agent.as_mut().unwrap();
        run.state = "needs_report".into();
        run.observed = Some(json!({"state":"finished","exit_code":1}));
    }
    app.store.lock().unwrap().write(|db|{
        db.save(&entry)?;
        let mut c:Card=db.get(&card.id)?;attention(db,&mut c,"Agent exited without an explicit outcome. Inspect the retained output before resuming.",app.now_ms())?;
        c.human_gate.as_mut().unwrap().terminal_id=Some(entry.id.clone());db.save(&c)
    }).unwrap();
    app.migrate_exit_failures().unwrap();
    let s = app.snapshot().unwrap();
    assert_eq!(s.terminals[0].agent.as_ref().unwrap().state, "failed");
    assert!(s.cards[0].human_gate.is_none());
    assert!(s.cards[0].attention.is_none());
    assert_eq!(canban_notifications::overview(&s)[0].group, "Closed");
    let mut entry = s.terminals[0].clone();
    entry.agent.as_mut().unwrap().state = "needs_report".into();
    app.store
        .lock()
        .unwrap()
        .write(|db| {
            db.save(&entry)?;
            let mut c: Card = db.get(&card.id)?;
            attention(db, &mut c, "Need a product decision", app.now_ms())?;
            c.human_gate.as_mut().unwrap().terminal_id = Some(entry.id.clone());
            db.save(&c)
        })
        .unwrap();
    app.migrate_exit_failures().unwrap();
    assert_eq!(
        app.snapshot().unwrap().cards[0]
            .human_gate
            .as_ref()
            .unwrap()
            .reason,
        "Need a product decision"
    );
}
