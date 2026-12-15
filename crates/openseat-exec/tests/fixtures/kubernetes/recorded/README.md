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

One file was written by hand from what a cluster answered (piece 6.1-H,
a one-node k3s 1.37.3 with containerd 2.3.7), and holds only the fields
that were read:

- `container-status-images-recorded.json`: the `image` and `imageID`
  fields of the container statuses of pods that name their images by
  digest, once while the node held each image under a tag as well, and
  once after the tags were removed. The test
  `a_status_names_an_image_by_its_id_only_while_the_node_holds_no_tag_of_it`
  reads it: the first form is a tag, which the kind does not take for an
  id; the second is the id.
