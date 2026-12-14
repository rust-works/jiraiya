#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::test_support::board_compare::{config, mount_board, mount_statuses, quick_filter};

fn client(server: &MockServer) -> AtlassianClient {
    AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
}

/// Boards 1 and 2, as `edit` leaves each of them, compared.
async fn compare_edited(
    edit: impl FnOnce(&mut Value, &mut Value),
    board_filters: Value,
    with_filters: Value,
) -> BoardComparison {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    let (mut board, mut with) = (config(1), config(2));
    edit(&mut board, &mut with);
    mount_board(&server, 1, board, board_filters).await;
    mount_board(&server, 2, with, with_filters).await;
    client(&server).compare_boards(1, 2).await.unwrap()
}

/// As [`compare_edited`], with no quick filters on either.
async fn compare_configs(edit: impl FnOnce(&mut Value, &mut Value)) -> BoardComparison {
    compare_edited(edit, json!([]), json!([])).await
}

fn settings(comparison: &BoardComparison) -> Vec<&str> {
    comparison
        .differences
        .iter()
        .map(|d| d.setting.as_str())
        .collect()
}

fn difference<'a>(comparison: &'a BoardComparison, setting: &str) -> &'a BoardDifference {
    comparison
        .differences
        .iter()
        .find(|d| d.setting == setting)
        .unwrap_or_else(|| panic!("no {setting}: {:?}", comparison.differences))
}

#[tokio::test]
async fn equal_settings_are_not_called_a_match_and_name_what_was_left_out() {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    mount_board(
        &server,
        1,
        config(1),
        json!([quick_filter(1, "Mine", "a = 1")]),
    )
    .await;
    mount_board(
        &server,
        2,
        config(2),
        json!([quick_filter(9, "Mine", "a = 1")]),
    )
    .await;

    let comparison = client(&server).compare_boards(1, 2).await.unwrap();

    assert_eq!(
        comparison.result,
        ComparisonResult::NoDifferencesInComparedSettings
    );
    assert!(comparison.differences.is_empty(), "{comparison:?}");
    assert!(comparison.not_read.is_empty(), "{comparison:?}");
    assert_eq!(comparison.compared, SETTINGS);
    let left_out = comparison.not_compared.join("\n");
    for what in [
        "swimlanes",
        "card layout",
        "board 1 uses filter 101",
        "board 2 uses filter 102",
        "feature toggles",
    ] {
        assert!(left_out.contains(what), "{what}: {left_out}");
    }
    // Every request was a read.
    assert!(server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| request.method.as_str() == "GET"));
}

#[tokio::test]
async fn one_filter_over_both_boards_is_not_listed_as_left_out() {
    let comparison = compare_configs(|board, with| {
        with["filter"] = board["filter"].clone();
    })
    .await;
    assert!(
        !comparison.not_compared.join("\n").contains("saved filters"),
        "{:?}",
        comparison.not_compared
    );
}

#[tokio::test]
async fn statuses_of_other_ids_are_the_same_by_name_and_category() {
    // Statuses 1 and 11 are both "To Do", as two team-managed projects have.
    let comparison = compare_configs(|_, with| {
        with["columnConfig"]["columns"][0]["statuses"] = json!([{"id": "11"}]);
    })
    .await;
    assert_eq!(
        comparison.result,
        ComparisonResult::NoDifferencesInComparedSettings
    );
    assert_eq!(
        comparison.matched_by_name,
        [StatusMatch {
            status: "To Do".to_string(),
            board_status_id: "1".to_string(),
            with_status_id: "11".to_string(),
        }]
    );
}

#[tokio::test]
async fn a_status_of_the_same_name_in_another_category_differs() {
    // Status 12 is "To Do" too, but in progress.
    let comparison = compare_configs(|_, with| {
        with["columnConfig"]["columns"][0]["statuses"] = json!([{"id": "12"}]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Different);
    let found = difference(&comparison, "statuses of column \"To Do\"");
    assert_eq!(found.board, "To Do (new, 1)");
    assert_eq!(found.with, "To Do (indeterminate, 12)");
    assert!(comparison.matched_by_name.is_empty());
}

#[tokio::test]
async fn statuses_in_another_order_or_number_differ() {
    let comparison = compare_configs(|board, with| {
        board["columnConfig"]["columns"][0]["statuses"] = json!([{"id": "1"}, {"id": "3"}]);
        with["columnConfig"]["columns"][0]["statuses"] = json!([{"id": "3"}, {"id": "1"}]);
        with["columnConfig"]["columns"][1]["statuses"] = json!([]);
    })
    .await;
    assert_eq!(
        settings(&comparison),
        [
            "statuses of column \"To Do\"",
            "statuses of column \"Done\""
        ]
    );
    assert_eq!(
        difference(&comparison, "statuses of column \"Done\"").with,
        "(no statuses)"
    );
}

#[tokio::test]
async fn an_unnamed_status_of_another_id_is_not_read_not_the_same() {
    let comparison = compare_configs(|board, with| {
        board["columnConfig"]["columns"][0]["statuses"] = json!([{"id": "404"}]);
        with["columnConfig"]["columns"][0]["statuses"] = json!([{"id": "405"}]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    assert_eq!(comparison.not_read.len(), 1, "{comparison:?}");
    assert_eq!(
        comparison.not_read[0].setting,
        "statuses of column \"To Do\""
    );
    assert!(comparison.not_read[0].reason.contains("404, 405"));
    assert!(!comparison.compared.contains(&STATUS_MAPPING));
    assert!(comparison.compared.contains(&COLUMN_LIMITS));
}

#[tokio::test]
async fn without_the_status_list_one_id_is_still_the_same_status() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/status"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    mount_board(&server, 1, config(1), json!([])).await;
    let mut with = config(2);
    with["columnConfig"]["columns"][1]["statuses"] = json!([{"id": "999"}]);
    mount_board(&server, 2, with, json!([])).await;

    let comparison = client(&server).compare_boards(1, 2).await.unwrap();

    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    assert_eq!(comparison.not_read.len(), 1, "{comparison:?}");
    assert_eq!(
        comparison.not_read[0].setting,
        "statuses of column \"Done\""
    );
}

#[tokio::test]
async fn columns_are_matched_by_name_and_each_unmatched_one_is_shown() {
    let comparison = compare_configs(|board, with| {
        // Two columns of one name, as a company-managed kanban board has.
        board["columnConfig"]["columns"] = json!([
            {"name": "Backlog", "statuses": []},
            {"name": "Backlog", "statuses": [{"id": "1"}]},
            {"name": "Done", "statuses": [{"id": "10"}]},
        ]);
        with["columnConfig"]["columns"] = json!([
            {"name": "Backlog", "statuses": []},
            {"name": "Done", "statuses": [{"id": "10"}], "max": 3},
            {"name": "Shipped", "statuses": [{"id": "3"}], "min": 1},
        ]);
    })
    .await;
    assert_eq!(
        settings(&comparison),
        [
            "columns (names and order)",
            "column \"Backlog\" (#2)",
            "maximum of column \"Done\"",
            "column \"Shipped\"",
        ]
    );
    assert_eq!(
        difference(&comparison, "column \"Backlog\" (#2)").with,
        "no such column"
    );
    assert_eq!(
        difference(&comparison, "column \"Shipped\"").with,
        "statuses: In Progress (indeterminate, 3); minimum: 1; maximum: (none)"
    );
    assert_eq!(
        difference(&comparison, "columns (names and order)").board,
        "\"Backlog\", \"Backlog\", \"Done\""
    );
}

#[tokio::test]
async fn columns_in_another_order_differ() {
    let comparison = compare_configs(|_, with| {
        let columns = with["columnConfig"]["columns"].as_array_mut().unwrap();
        columns.reverse();
    })
    .await;
    assert_eq!(settings(&comparison), ["columns (names and order)"]);
}

#[tokio::test]
async fn limits_type_sub_query_estimation_and_rank_differences_are_found() {
    let comparison = compare_configs(|board, with| {
        with["type"] = json!("kanban");
        with["columnConfig"]["constraintType"] = json!("issueCount");
        with["columnConfig"]["columns"][0]["min"] = json!(2);
        board["subQuery"] = json!({"query": "a = 1"});
        with["subQuery"] = json!({"query": "a = 2"});
        with.as_object_mut().unwrap().remove("estimation");
        with["ranking"] = json!({"rankCustomFieldId": 7});
    })
    .await;
    assert_eq!(
        settings(&comparison),
        [
            "board type",
            "what column limits count",
            "minimum of column \"To Do\"",
            "sub-query",
            "estimation",
            "rank field",
        ]
    );
    assert_eq!(
        difference(&comparison, "estimation").board,
        "field customfield_10016 (Story Points)"
    );
    assert_eq!(difference(&comparison, "estimation").with, "none reported");
}

#[tokio::test]
async fn a_blank_sub_query_is_none_and_space_around_one_does_not_count() {
    let comparison = compare_configs(|board, with| {
        board["subQuery"] = json!({"query": "  "});
        with.as_object_mut().unwrap().remove("subQuery");
    })
    .await;
    assert!(comparison.differences.is_empty(), "{comparison:?}");
    let comparison = compare_configs(|board, with| {
        board["subQuery"] = json!({"query": "a = 1 "});
        with["subQuery"] = json!({"query": "a = 1"});
    })
    .await;
    assert!(comparison.differences.is_empty(), "{comparison:?}");
}

#[tokio::test]
async fn estimation_is_compared_by_type_and_field_id() {
    // The same ID under another display name is the same field.
    let comparison = compare_configs(|_, with| {
        with["estimation"]["field"]["displayName"] = json!("Points");
    })
    .await;
    assert!(comparison.differences.is_empty(), "{comparison:?}");

    let comparison = compare_configs(|_, with| {
        with["estimation"] = json!({"type": "issueCount"});
    })
    .await;
    assert_eq!(difference(&comparison, "estimation").with, "issueCount");

    let comparison = compare_configs(|_, with| {
        with["estimation"]["field"]["fieldId"] = json!("customfield_2");
    })
    .await;
    assert_eq!(settings(&comparison), ["estimation"]);
}

#[tokio::test]
async fn what_jira_leaves_out_of_both_boards_is_not_read() {
    let comparison = compare_configs(|board, with| {
        for config in [board, with] {
            let config = config.as_object_mut().unwrap();
            config.remove("type");
            config.remove("ranking");
            config.remove("columnConfig");
        }
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    let unread: Vec<&str> = comparison
        .not_read
        .iter()
        .map(|u| u.setting.as_str())
        .collect();
    assert_eq!(
        unread,
        [
            "board type",
            "columns, status mapping and column limits",
            "rank field"
        ]
    );
    assert_eq!(comparison.compared, [SUB_QUERY, ESTIMATION, QUICK_FILTERS]);
}

#[tokio::test]
async fn a_limit_type_or_estimation_jira_does_not_report_is_not_read() {
    let comparison = compare_configs(|board, with| {
        for config in [board, with] {
            config["columnConfig"]
                .as_object_mut()
                .unwrap()
                .remove("constraintType");
            config.as_object_mut().unwrap().remove("estimation");
        }
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    assert_eq!(
        comparison.not_read[1].reason,
        "Jira reported none for board 1 and 2, which is not a kanban board"
    );
    assert!(!comparison.compared.contains(&COLUMN_LIMITS));
    assert!(!comparison.compared.contains(&ESTIMATION));

    let comparison = compare_configs(|board, with| {
        for config in [board, with] {
            config["estimation"] = json!({"type": "field"});
        }
    })
    .await;
    assert_eq!(comparison.not_read[0].reason, "Jira did not name the field");
}

#[tokio::test]
async fn quick_filters_are_matched_by_name_whatever_their_ids() {
    let described = |id: u64, name: &str, jql: &str, description: &str| {
        let mut filter = quick_filter(id, name, jql);
        filter["description"] = json!(description);
        filter
    };
    let comparison = compare_edited(
        |_, _| {},
        json!([
            quick_filter(1, "Mine", "assignee = currentUser()"),
            described(2, "New", "created > -1d", "Today's"),
            quick_filter(3, "Bugs", "type = Bug"),
        ]),
        json!([
            described(8, "New", "created > -2d", "Yesterday's"),
            quick_filter(7, "Mine", "assignee = currentUser() "),
            quick_filter(9, "Tasks", "type = Task"),
        ]),
    )
    .await;
    assert_eq!(
        settings(&comparison),
        [
            "quick filters (names and order)",
            "JQL of quick filter \"New\"",
            "description of quick filter \"New\"",
            "quick filter \"Bugs\"",
            "quick filter \"Tasks\"",
        ]
    );
    let bugs = difference(&comparison, "quick filter \"Bugs\"");
    assert_eq!(bugs.board, "JQL: type = Bug");
    assert_eq!(bugs.with, "no such quick filter");
    let none = difference(&comparison, "description of quick filter \"New\"");
    assert_eq!(none.board, "Today's");
}

#[tokio::test]
async fn quick_filters_that_cannot_be_read_are_not_read_even_on_both_boards() {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    for board in [1, 2] {
        Mock::given(method("GET"))
            .and(path(format!("/rest/agile/1.0/board/{board}/configuration")))
            .respond_with(ResponseTemplate::new(200).set_body_json(config(board)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/rest/agile/1.0/board/{board}/quickfilter")))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
    }

    let comparison = client(&server).compare_boards(1, 2).await.unwrap();

    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    let unread: Vec<&str> = comparison
        .not_read
        .iter()
        .map(|u| u.setting.as_str())
        .collect();
    assert_eq!(
        unread,
        ["quick filters of board 1", "quick filters of board 2"]
    );
    assert!(!comparison.compared.contains(&QUICK_FILTERS));
}

#[tokio::test]
async fn a_board_that_cannot_be_read_fails_the_comparison() {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    mount_board(&server, 1, config(1), json!([])).await;
    Mock::given(method("GET"))
        .and(path("/rest/agile/1.0/board/2/configuration"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let err = client(&server).compare_boards(1, 2).await.unwrap_err();
    assert!(format!("{err:#}").contains("board 2"), "{err:#}");
}

#[tokio::test]
async fn refused_credentials_on_the_quick_filters_fail_the_comparison() {
    let server = MockServer::start().await;
    mount_statuses(&server).await;
    Mock::given(method("GET"))
        .and(path("/rest/agile/1.0/board/1/configuration"))
        .respond_with(ResponseTemplate::new(200).set_body_json(config(1)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/agile/1.0/board/1/quickfilter"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    assert!(client(&server).compare_boards(1, 2).await.is_err());
}

#[tokio::test]
async fn a_board_is_not_compared_with_itself() {
    let server = MockServer::start().await;
    let err = client(&server).compare_boards(3, 3).await.unwrap_err();
    assert!(err.to_string().contains("two different boards"), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn two_kanban_boards_estimate_nothing_alike() {
    let comparison = compare_configs(|board, with| {
        for config in [board, with] {
            config["type"] = json!("kanban");
            config.as_object_mut().unwrap().remove("estimation");
        }
    })
    .await;
    assert_eq!(
        comparison.result,
        ComparisonResult::NoDifferencesInComparedSettings
    );
    assert_eq!(comparison.compared, SETTINGS);
}

#[tokio::test]
async fn what_jira_names_only_in_part_is_shown_with_what_it_has() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/status"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!([{"id": "1", "name": "To Do"}])),
        )
        .mount(&server)
        .await;
    let (mut board, mut with) = (config(1), config(2));
    board.as_object_mut().unwrap().remove("filter");
    board["estimation"]["field"] = json!({"fieldId": "customfield_1"});
    with["columnConfig"]["columns"][0]["statuses"] = json!([]);
    mount_board(&server, 1, board, json!([])).await;
    mount_board(&server, 2, with, json!([quick_filter(5, "Mine", "a = 1")])).await;

    let comparison = client(&server).compare_boards(1, 2).await.unwrap();

    assert_eq!(
        difference(&comparison, "statuses of column \"To Do\"").board,
        "To Do (1)"
    );
    assert_eq!(
        difference(&comparison, "estimation").board,
        "field customfield_1"
    );
    assert_eq!(
        difference(&comparison, "quick filters (names and order)").board,
        "(none)"
    );
    assert!(comparison
        .not_compared
        .join("\n")
        .contains("board 1 names no filter, board 2 uses filter 102"));
}

/// Sets the statuses of column `at` of `config`.
fn map(config: &mut Value, at: usize, ids: &[&str]) {
    let statuses: Vec<Value> = ids.iter().map(|id| json!({"id": id})).collect();
    config["columnConfig"]["columns"][at]["statuses"] = Value::Array(statuses);
}

#[tokio::test]
async fn over_one_filter_another_id_is_another_status() {
    // Two team-managed projects in one filter, each with its own "Done".
    let comparison = compare_configs(|board, with| {
        with["filter"] = board["filter"].clone();
        map(with, 1, &["20"]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Different);
    assert_eq!(settings(&comparison), ["statuses of column \"Done\""]);
    assert!(comparison.matched_by_name.is_empty());

    // The two swapped between columns, so every issue changes column.
    let comparison = compare_configs(|board, with| {
        with["filter"] = board["filter"].clone();
        map(board, 0, &["10"]);
        map(board, 1, &["20"]);
        map(with, 0, &["20"]);
        map(with, 1, &["10"]);
    })
    .await;
    assert_eq!(
        settings(&comparison),
        [
            "statuses of column \"To Do\"",
            "statuses of column \"Done\""
        ]
    );
}

#[tokio::test]
async fn a_status_the_other_board_maps_elsewhere_is_not_matched_by_name() {
    // Two filters, and both boards know both "Done" statuses.
    let comparison = compare_configs(|board, with| {
        map(board, 0, &["10"]);
        map(board, 1, &["20"]);
        map(with, 0, &["20"]);
        map(with, 1, &["10"]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Different);
    assert_eq!(comparison.differences.len(), 2);
    assert!(comparison.matched_by_name.is_empty());

    // Only the first board has 20 elsewhere; only the other has 10.
    for side in [0, 1] {
        let comparison = compare_configs(|board, with| {
            let (first, other) = if side == 0 {
                (board, with)
            } else {
                (with, board)
            };
            map(first, 0, &["20"]);
            map(other, 1, &["20"]);
        })
        .await;
        assert!(comparison.matched_by_name.is_empty(), "{comparison:?}");
        assert_eq!(comparison.result, ComparisonResult::Different);
    }
}

#[tokio::test]
async fn a_match_by_name_says_what_it_cannot_see() {
    let ambiguity = "whether the statuses under `matched_by_name` stand for each other";
    let comparison = compare_configs(|_, with| map(with, 1, &["20"])).await;
    assert_eq!(
        comparison.result,
        ComparisonResult::NoDifferencesInComparedSettings
    );
    assert_eq!(comparison.matched_by_name.len(), 1);
    assert!(comparison.not_compared.join("\n").contains(ambiguity));

    let comparison = compare_configs(|_, _| {}).await;
    assert!(!comparison.not_compared.join("\n").contains(ambiguity));
}

#[tokio::test]
async fn without_both_filters_another_id_is_not_read() {
    let comparison = compare_configs(|board, with| {
        board.as_object_mut().unwrap().remove("filter");
        map(with, 1, &["20"]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    assert!(comparison.not_read[0]
        .reason
        .starts_with("Jira did not report both boards' filters"));
    assert!(comparison.matched_by_name.is_empty());
}

#[tokio::test]
async fn an_unnamed_status_does_not_hide_a_difference_beside_it() {
    // 404 is on both at one place, so only Done against Closed needs judging.
    let comparison = compare_configs(|board, with| {
        map(board, 1, &["10", "404"]);
        map(with, 1, &["30", "404"]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Different);
    assert!(comparison.not_read.is_empty(), "{comparison:?}");

    // Even with another unnamed pair beside the named mismatch.
    let comparison = compare_configs(|board, with| {
        map(board, 1, &["10", "404"]);
        map(with, 1, &["30", "405"]);
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Different);

    // An unnamed status both boards hold at one place is judged by its ID.
    let comparison = compare_configs(|board, with| {
        map(board, 1, &["10", "404"]);
        map(with, 1, &["20", "404"]);
    })
    .await;
    assert_eq!(
        comparison.result,
        ComparisonResult::NoDifferencesInComparedSettings
    );
}

#[tokio::test]
async fn a_quick_filter_without_its_jql_is_not_read() {
    let without = json!({"id": 1, "name": "Mine"});
    for (board, with) in [
        (without.clone(), without.clone()),
        (quick_filter(2, "Mine", "a = 1"), without.clone()),
    ] {
        let comparison = compare_edited(|_, _| {}, json!([board]), json!([with])).await;
        assert_eq!(comparison.result, ComparisonResult::Incomplete);
        assert_eq!(
            comparison.not_read[0].setting,
            "JQL of quick filter \"Mine\""
        );
        assert!(!comparison.compared.contains(&QUICK_FILTERS));
    }
    let comparison = compare_edited(|_, _| {}, json!([without]), json!([])).await;
    assert_eq!(
        difference(&comparison, "quick filter \"Mine\"").board,
        "JQL: not reported"
    );
}

#[tokio::test]
async fn only_a_kanban_board_may_leave_estimation_out() {
    // A team-managed board may have sprints.
    let comparison = compare_configs(|board, with| {
        for config in [board, with] {
            config["type"] = json!("simple");
            config.as_object_mut().unwrap().remove("estimation");
        }
    })
    .await;
    assert_eq!(comparison.result, ComparisonResult::Incomplete);
    assert!(!comparison.compared.contains(&ESTIMATION));
}

#[tokio::test]
async fn credentials_jira_rejects_on_the_quick_filters_fail_the_comparison() {
    for status in [200, 401] {
        let server = MockServer::start().await;
        mount_statuses(&server).await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/1/quickfilter"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("x-seraph-loginreason", "AUTHENTICATED_FAILED")
                    .set_body_json(json!({"values": [], "isLast": true})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/1/configuration"))
            .respond_with(ResponseTemplate::new(200).set_body_json(config(1)))
            .mount(&server)
            .await;
        let err = client(&server).compare_boards(1, 2).await.unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<AtlassianError>(),
                Some(AtlassianError::CredentialsRejected { .. })
            ),
            "{status}: {err:#}"
        );
    }
}

#[test]
fn the_result_word_is_the_one_serialized() {
    for result in [
        ComparisonResult::Different,
        ComparisonResult::NoDifferencesInComparedSettings,
        ComparisonResult::Incomplete,
    ] {
        assert_eq!(serde_json::to_value(result).unwrap(), result.as_str());
    }
}
