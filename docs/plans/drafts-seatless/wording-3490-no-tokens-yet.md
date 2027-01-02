# #3490: what a node says while it doesn't have the cluster's tokens

Draft for the maintainer, 2 January 2027. Both are 503 answers from the API, and
`relish` prints them. The health route and the login page still answer.

**1. The node has just joined or restarted.** It usually lasts about five seconds.
If the leader can't be reached, it lasts until it can.

> this node doesn't have the cluster's tokens yet, so it can't check who you are;
> try again shortly, or ask another node

**2. The node has no council seat, and the cluster is plaintext.** It lasts for as
long as the node has no seat.

> this node can't check who you are: on a plaintext cluster only council nodes
> have the cluster's tokens, and this node has no council seat; ask a council
> node with --endpoint

Today such a node answers everybody without asking for a token. Scripts that use
it without a token stop working. The cluster itself keeps working: the nodes use
their own token, which isn't affected.

**For the manual** (`07_diagnostics.md`, beside the 503 for a node that's cut off):

> - A 503 "doesn't have the cluster's tokens yet" comes from a node that has just
>   joined or restarted. If it doesn't go away, the node can't reach the leader.
> - A 503 "only council nodes have the cluster's tokens" comes from a node
>   without a council seat on a plaintext cluster. It doesn't go away. Ask a
>   council node, or set up the cluster with certificates.
