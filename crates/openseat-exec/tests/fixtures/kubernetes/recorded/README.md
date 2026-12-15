# Answers of a real cluster

Only files that a cluster answered belong here. They are written by
`tests/cluster/kubernetes/chart-tests.sh` when `OPENSEAT_TEST_RECORD_DIR`
is set, and copied here unchanged:

- `pod-planned-recorded.json`: the pod builder's `pod-planned.json` with
  the test installation's names, as it was sent;
- `pod-admitted-recorded.json`: the API server's answer to a server-side
  dry run of it, as the Hub's service account;
- `pod-pending-recorded.json`: the same pod created for real and read
  back.

The test `the_pod_a_cluster_admitted_is_the_pod_that_was_sent` compares
them. While they are not here it compares nothing and says so.
