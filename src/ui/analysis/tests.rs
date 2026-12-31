use super::*;

#[test]
fn group_bars_use_the_matched_scope_and_keep_unknown_costs_empty() {
    let mut item = Totals {
        total: Some(5),
        ..Default::default()
    };
    let matched = Totals {
        total: Some(20),
        estimated_usd: Some(50),
        ..Default::default()
    };
    assert_eq!(group_share(&item, &matched, Sort::Tokens), 0.25);
    assert_eq!(group_share(&item, &matched, Sort::Cost), 0.);
    item.estimated_usd = Some(25);
    assert_eq!(group_share(&item, &matched, Sort::Cost), 0.5);
    assert_eq!(group_share(&item, &matched, Sort::Recent), 0.);
    assert_eq!(group_share(&item, &Totals::default(), Sort::Tokens), 0.);
}

#[test]
fn recent_activity_uses_local_days_and_keeps_seconds_across_new_year() {
    let time = Local.with_ymd_and_hms(2026, 12, 31, 23, 59, 48).unwrap();
    let stamp = Some(time.timestamp());
    let day = time.date_naive();
    let next = day.succ_opt().unwrap();
    for (today, label) in [
        (day, "今天"),
        (next, "昨天"),
        (next.succ_opt().unwrap(), "2026-12-31"),
    ] {
        assert_eq!(
            last_activity(stamp, today),
            (label.into(), "23:59:48".into())
        );
    }
    assert_eq!(last_activity(None, day), (String::new(), "—".into()));
}

#[test]
fn workspace_only_filters_can_disable_inference_without_codex_actions() {
    for (source, can_infer, codex) in [
        (None, true, true),
        (Some("codex"), true, true),
        (Some("gemini"), true, false),
        (Some("agy"), true, false),
        (Some("opencode"), false, false),
        (Some("claude"), false, false),
    ] {
        for (directory, reviewing) in [(true, false), (false, false), (true, true)] {
            let mut view = AnalysisView {
                directory,
                reviewing,
                ..Default::default()
            };
            inference_controls(&mut view, source, None);
            assert_eq!(
                !view.review_button.is_empty(),
                directory && !reviewing && codex
            );
            inference_controls(&mut view, source, Some(2));
            assert_eq!(view.can_infer, directory && !reviewing && can_infer);
            assert_eq!(
                !view.review_button.is_empty(),
                directory && !reviewing && codex
            );
        }
    }
}

#[test]
fn failed_analysis_may_only_reuse_the_same_page_and_sort() {
    let query = crate::domain::Query::default();
    let mut state = State::default();
    state.selection.page = 2;
    state.selection.sort = Sort::Cost;
    state.prepare_page(&query);
    state.result = Some(Box::default());
    state.prepare_page(&query);
    state.pending = Some(9);
    assert!(!state.apply(9, None));
    assert!(state.result.is_some());
    assert_eq!(state.selection.page, 2);
    assert_eq!(state.selection.sort, Sort::Cost);
    state.selection.page = 1;
    state.prepare_page(&query);
    assert!(state.result.is_none());
    state.result = Some(Box::default());
    state.selection.sort = Sort::Tokens;
    state.prepare_page(&query);
    assert!(state.result.is_none());
    state.result = Some(Box::default());
    state.prepare_page(&crate::domain::Query {
        model: Some("other".into()),
        ..query
    });
    assert!(state.result.is_none());
}

#[test]
fn retained_analysis_can_drop_old_titles_without_replacing_a_pending_page() {
    let mut page = Analysis::default();
    page.session_names
        .insert(Bucket::Known("abcd1234ef:codex".into()), "old".into());
    let mut state = State {
        result: Some(Box::new(page)),
        pending: Some(2),
        ..Default::default()
    };
    assert!(state.prepare_labels(3, true).is_none());
    assert_eq!(state.result.as_ref().unwrap().session_names.len(), 1);
    assert!(state.prepare_labels(4, false).is_none());
    assert!(state.result.as_ref().unwrap().session_names.is_empty());
    assert!(!state.labels(4, Default::default()));
    assert!(!state.apply(2, Some(Box::default())));
    assert!(state.prepare_labels(5, true).is_some());
    assert!(!state.labels(2, Default::default()));
    assert!(state.labels(5, Default::default()));
}

#[test]
fn retrying_the_same_snapshot_clears_transient_feedback() {
    let mut state = State::default();
    let version = ReportVersion::default();
    let dates = (None, None);
    state.set_snapshot(version, dates);
    state.pending = Some(1);
    assert!(!state.apply(1, None));
    assert!(state.load == ListLoad::Failed);
    state.set_snapshot(version, dates);
    assert!(state.load == ListLoad::Ready && state.message.is_empty());
    state.pending = Some(2);
    assert!(state.apply(
        2,
        Some(Box::new(Analysis {
            stale: true,
            ..Default::default()
        }))
    ));
    assert!(state.load == ListLoad::Refreshing);
    state.set_snapshot(version, dates);
    state.pending = Some(3);
    assert!(!state.apply(2, None));
    assert!(!state.apply(3, Some(Box::default())));
    assert!(state.load == ListLoad::Ready && state.message.is_empty());
    state.saved(true);
    state.set_snapshot(version, dates);
    assert!(state.message.contains("已保存"));
}

#[test]
fn scoped_cards_use_the_matched_totals_not_one_page_or_the_entire_report() {
    let mut data = Analysis {
        matched: Totals {
            records: 90,
            total: Some(1_248_000),
            estimated_usd: Some(12_800_000_000_000),
            cache_sample: crate::domain::CacheSample {
                input: 1000,
                read: 285,
                records: 17,
            },
            ..Default::default()
        },
        identified: Totals {
            total: Some(936_000),
            ..Default::default()
        },
        page: 1,
        group_count: 60,
        ..Default::default()
    };
    let mut view = AnalysisView {
        filtered: true,
        directory: true,
        ..Default::default()
    };
    fill_cards(&mut view, &data, false);
    assert_eq!(view.token_value, "124.80万");
    assert_eq!(view.summary.records, "90");
    assert_eq!(view.group_note, "60 个目录");
    assert_eq!(view.summary.spent, "$12.80");
    assert_eq!(view.summary.cache_rate, "28.5%");
    assert_eq!(view.summary.cache_records, "17");
    assert_eq!(view.share, "75.0%");
    assert_eq!(view.share_note, "93.60万 / 124.80万");
    data.matched.incomplete = true;
    data.matched.cache_sample = Default::default();
    fill_cards(&mut view, &data, false);
    assert_eq!(view.share, "—");
    assert_eq!(view.summary.cache_rate, "—");
}

#[test]
fn midnight_rollover_resets_drilldown_and_parent_pages_without_database_changes() {
    let mut state = State::default();
    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 31);
    state.set_snapshot(ReportVersion::default(), (day, day));
    state.selection.page = 3;
    state.parents.push(state.selection.clone());
    state.set_snapshot(ReportVersion::default(), (day, day));
    assert_eq!(state.selection.page, 3);
    let next = day.unwrap().succ_opt();
    state.set_snapshot(ReportVersion::default(), (next, next));
    assert_eq!(state.selection.page, 0);
    assert_eq!(state.parents[0].page, 0);
}

#[test]
fn change_filter_preserves_the_other_dimension_and_original_query() {
    let query = super::super::Query {
        start: chrono::NaiveDate::from_ymd_opt(2026, 12, 11),
        end: chrono::NaiveDate::from_ymd_opt(2026, 12, 17),
        source: Some("codex".into()),
        ..Default::default()
    };
    let mut state = State {
        filter: Some(ChangeFilter::Model(String::new())),
        ..Default::default()
    };
    let model = state.query(&query);
    assert_eq!(model.model.as_deref(), Some(""));
    assert_eq!(model.source, query.source);
    assert_eq!((model.start, model.end), (query.start, query.end));
    assert!(query.model.is_none());
    let by_model = super::super::Query {
        model: Some("gpt-5.4".into()),
        source: None,
        ..query
    };
    state.filter = Some(ChangeFilter::Source("codex".into()));
    let tool = state.query(&by_model);
    assert_eq!(tool.source.as_deref(), Some("codex"));
    assert_eq!(tool.model, by_model.model);
    assert!(by_model.source.is_none());
}

#[test]
fn local_alias_overrides_upstream_title_but_preserves_the_short_id() {
    let key = Bucket::Known("abcd1234ef:codex".into());
    let session = |alias, title| display_title(&key, Dimension::Session, alias, title);
    assert_eq!(
        session(Some("别名"), Some("标题")),
        ("别名".into(), "abcd1234".into())
    );
    assert_eq!(
        session(None, Some("标题")),
        ("标题".into(), "abcd1234".into())
    );
    assert_eq!(
        session(None, None),
        ("会话 · abcd1234".into(), String::new())
    );
}

#[test]
fn directory_path_replaces_id_and_remains_visible_with_alias() {
    let key = Bucket::Known("abcd1234ef:codex".into());
    let directory = |alias, path| display_title(&key, Dimension::Directory, alias, path);
    let path = r"C:\开发 目录\api";
    assert_eq!(directory(None, Some(path)), (path.into(), String::new()));
    let deep = r"C:\开发 目录\desktop\sources\workspace\日志分析\客户端";
    assert_eq!(directory(None, Some(deep)).0, format!("客户端 · {deep}"));
    assert_eq!(
        directory(Some("项目"), Some(deep)).0,
        format!("项目 · {deep}")
    );
    assert_eq!(
        directory(Some("后端"), Some(path)).0,
        format!("后端 · {path}")
    );
    assert_eq!(directory(None, None).0, "工作目录 · abcd1234");
    assert_eq!(directory(Some("后端"), None).0, "后端 · abcd1234");
    assert_eq!(
        display_title(&Bucket::Unknown, Dimension::Directory, None, Some(path)).0,
        "未归属"
    );
}
