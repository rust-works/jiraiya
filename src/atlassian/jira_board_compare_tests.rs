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
        "Jira reported none for scrum board 1 and 2"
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
