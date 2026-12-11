//! Every GraphQL document the adapter sends, as constants.
//!
//! Checked against Linear's published SDK schema
//! (`linear/linear` `packages/sdk/src/schema.graphql`, commit
//! `c63e12e087dbdb34deb75bda112d2afbea0e94fe`, 2026-12-09):
//! - `searchIssues(term:, filter:, first:, after:, includeArchived:)` returns
//!   `IssueSearchPayload { nodes: [IssueSearchResult!]! }`, a distinct type
//!   with the same issue fields, hence [`ISSUE_SEARCH_FIELDS`];
//! - `IssueUpdateInput.addedLabelIds` / `removedLabelIds`,
//!   `IssueCreateInput.parentId`, `Issue.labels(filter:)`,
//!   `users(filter: UserFilter)` with `displayName` / `email`
//!   `eqIgnoreCase`, `IssueLabelFilter.team: NullableTeamFilter { null }`,
//!   `PaginationOrderBy.updatedAt`, `IssueRelationType.blocks`.
//!
//! Every query stays within [`crate::complexity::BUDGET`]
//! (`complexity::tests::every_query_within_budget`): outer pages are 25
//! issues, nested `labels` / `inverseRelations` are 20 with `hasNextPage`
//! follow-ups ([`ISSUE_LABELS`], [`ISSUE_RELATIONS`]), and `children` is
//! only read by the demotion check ([`ISSUE_CHILDREN`]).

/// Issues per listing page.
pub const PAGE_SIZE: usize = 25;
/// Labels / relations read inline per issue before a follow-up.
pub const NESTED_SIZE: usize = 20;

/// The issue fields shared by every issue-returning operation.
macro_rules! issue_fields {
    () => {
        "id identifier title description url priority createdAt updatedAt archivedAt trashed \
         team { id key } \
         state { id name type } \
         assignee { id displayName } \
         labels(first: 20) { nodes { id name } pageInfo { hasNextPage endCursor } } \
         parent { id identifier team { key } labels(filter: { name: { eq: \"node\" } }, first: 1) { nodes { name } } } \
         inverseRelations(first: 20) { nodes { id type issue { id identifier team { key } state { type } } } pageInfo { hasNextPage endCursor } }"
    };
}

pub const ISSUE_FIELDS: &str = concat!("fragment IssueFields on Issue { ", issue_fields!(), " }");
pub const ISSUE_SEARCH_FIELDS: &str = concat!(
    "fragment IssueSearchFields on IssueSearchResult { ",
    issue_fields!(),
    " }"
);

pub const VIEWER: &str = "query AbViewer { viewer { id displayName } }";

pub const TEAM: &str = "query AbTeam($key: String!) { teams(filter: { key: { eq: $key } }, first: 1) { nodes { id key name states(first: 100) { nodes { id name type position } } } } }";

pub const ISSUE: &str = concat!(
    "query AbIssue($id: String!) { issue(id: $id) { ...IssueFields } } ",
    "fragment IssueFields on Issue { ",
    issue_fields!(),
    " }"
);

pub const ISSUE_LIST: &str = concat!(
    "query AbIssueList($filter: IssueFilter!, $after: String, $includeArchived: Boolean!) { ",
    "issues(filter: $filter, first: 25, after: $after, includeArchived: $includeArchived) { ",
    "nodes { ...IssueFields } pageInfo { hasNextPage endCursor } } } ",
    "fragment IssueFields on Issue { ",
    issue_fields!(),
    " }"
);

pub const ISSUE_DELTA: &str = concat!(
    "query AbIssueDelta($filter: IssueFilter!, $after: String) { ",
    "issues(filter: $filter, first: 25, after: $after, includeArchived: true, orderBy: updatedAt) { ",
    "nodes { ...IssueFields } pageInfo { hasNextPage endCursor } } } ",
    "fragment IssueFields on Issue { ",
    issue_fields!(),
    " }"
);

pub const SEARCH: &str = concat!(
    "query AbSearch($term: String!, $filter: IssueFilter, $after: String) { ",
    "searchIssues(term: $term, filter: $filter, first: 25, after: $after, includeArchived: true) { ",
    "nodes { ...IssueSearchFields } pageInfo { hasNextPage endCursor } } } ",
    "fragment IssueSearchFields on IssueSearchResult { ",
    issue_fields!(),
    " }"
);

pub const ISSUE_CHILDREN: &str = "query AbIssueChildren($id: String!) { issue(id: $id) { id children(first: 1) { nodes { id } } } }";

pub const ISSUE_LABELS: &str = "query AbIssueLabels($id: String!, $after: String) { issue(id: $id) { labels(first: 100, after: $after) { nodes { id name } pageInfo { hasNextPage endCursor } } } }";

pub const ISSUE_RELATIONS: &str = "query AbIssueRelations($id: String!, $after: String) { issue(id: $id) { inverseRelations(first: 100, after: $after) { nodes { id type issue { id identifier team { key } state { type } } } pageInfo { hasNextPage endCursor } } } }";

pub const ISSUE_ANCESTOR: &str = "query AbIssueAncestor($id: String!) { issue(id: $id) { id identifier team { key } parent { id identifier team { key } } } }";

pub const LABELS: &str = "query AbLabels($name: String!, $teamId: ID!) { issueLabels(filter: { and: [{ name: { eqIgnoreCase: $name } }, { or: [{ team: { id: { eq: $teamId } } }, { team: { null: true } }] }] }, first: 50) { nodes { id name isGroup team { id } } } }";

pub const USERS: &str = "query AbUsers($name: String!) { users(filter: { or: [{ displayName: { eqIgnoreCase: $name } }, { email: { eqIgnoreCase: $name } }] }, first: 10) { nodes { id displayName email active } } }";

pub const ISSUE_CREATE: &str = concat!(
    "mutation AbIssueCreate($input: IssueCreateInput!) { issueCreate(input: $input) { success issue { ...IssueFields } } } ",
    "fragment IssueFields on Issue { ",
    issue_fields!(),
    " }"
);

pub const ISSUE_UPDATE: &str = concat!(
    "mutation AbIssueUpdate($id: String!, $input: IssueUpdateInput!) { issueUpdate(id: $id, input: $input) { success issue { ...IssueFields } } } ",
    "fragment IssueFields on Issue { ",
    issue_fields!(),
    " }"
);

pub const LABEL_CREATE: &str = "mutation AbLabelCreate($input: IssueLabelCreateInput!) { issueLabelCreate(input: $input) { success issueLabel { id name isGroup team { id } } } }";

pub const RELATION_CREATE: &str = "mutation AbRelationCreate($input: IssueRelationCreateInput!) { issueRelationCreate(input: $input) { success } }";

pub const RELATION_DELETE: &str =
    "mutation AbRelationDelete($id: String!) { issueRelationDelete(id: $id) { success } }";

/// Every operation (name, document), for the complexity test and mocks.
pub const ALL: &[(&str, &str)] = &[
    ("AbViewer", VIEWER),
    ("AbTeam", TEAM),
    ("AbIssue", ISSUE),
    ("AbIssueList", ISSUE_LIST),
    ("AbIssueDelta", ISSUE_DELTA),
    ("AbSearch", SEARCH),
    ("AbIssueChildren", ISSUE_CHILDREN),
    ("AbIssueLabels", ISSUE_LABELS),
    ("AbIssueRelations", ISSUE_RELATIONS),
    ("AbIssueAncestor", ISSUE_ANCESTOR),
    ("AbLabels", LABELS),
    ("AbUsers", USERS),
    ("AbIssueCreate", ISSUE_CREATE),
    ("AbIssueUpdate", ISSUE_UPDATE),
    ("AbLabelCreate", LABEL_CREATE),
    ("AbRelationCreate", RELATION_CREATE),
    ("AbRelationDelete", RELATION_DELETE),
];
