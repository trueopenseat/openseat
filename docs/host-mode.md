# The `host` mode

`content.mode = "host"` serves every space on one host name under a path:
`https://apps.example-apps.com/s/<space>/` and `/<alias>/`. It needs one DNS
name and one ordinary certificate for content, where the default
`subdomain` mode needs a wildcard DNS record and a wildcard certificate. The
price is that **spaces are not protected from each other**: they share one
browser origin, so a page of one space can act, as the person looking at it,
on every space that person may open. Use it only where every publisher is
trusted with the viewers of every other publisher. The Hub itself stays
protected, because its host is a different origin.

The mode is described in full in [addresses.md](./addresses.md):

*   [The `host` mode](./addresses.md#the-host-mode): the configuration,
    what the Hub does with paths, prefixes, cookies and headers in this
    mode, and what it refuses.
*   [What a publisher can do to a viewer](./addresses.md#what-a-publisher-can-do-to-a-viewer):
    what is not protected, said plainly.
*   [How the content session is made](./addresses.md#how-the-content-session-is-made):
    why the Hub shows a "Continue" button once for each content session.
*   [The addresses of a space](./addresses.md#the-addresses-of-a-space):
    aliases, which this mode serves as `/<alias>/`.

A command-line client of stage 1 cannot read the answer of a Hub in this
mode, because the field `content_mode` has the new value `"host"`. In
`subdomain` mode it works as before.
