Kubeconfig files of the forms a Hub outside the cluster takes (stage 6,
C98, piece 6.4-I), each in the shape its tool writes: `kubectl config`
with a token and a second context, a token file, a k3s-style file with
inline client certificate data, a kubeadm-style file with certificate
files, an `aws eks update-kubeconfig`-style `exec` plug-in of `v1beta1`,
and a `gke-gcloud-auth-plugin`-style `exec` plug-in of `v1`.

The tests put the test server's address, authority and credentials in
place of the `@...@` marks; the plug-in's command is a script the test
writes. The names and addresses are of the documentation ranges.
