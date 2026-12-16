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
- `container-status-image-cases-recorded.json`: the same two fields for
  seven pods of one container each, by how the node came to hold the
  image: imported with a tag, imported and the tag removed, pulled from a
  registry by a platform digest, by an index digest, by a platform digest
  after its index, by a tag, and by a digest after another pod had pulled
  a tag of it. The config digest of each image is beside it, as the tool
  that built or pulled it named it. The test
  `what_a_node_reports_for_an_image_by_how_it_came_to_hold_it` reads it:
  `image` is the config digest whenever the node holds no tag of the
  image, whatever digest the pod named, and the tag whenever it holds
  one, also a tag that another pod pulled; `imageID` is a manifest's or
  an index's digest, never the config digest, and depends on what the
  node pulled first, so no id is derived from it.
