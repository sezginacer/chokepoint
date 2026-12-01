# Security policy

chokepoint is a **test tool**. Run it in test and staging environments only, never as a
public-facing service.

- The admin API (`/__admin/*`) has no authentication. Anyone who can reach the port can
  change the config. Keep it on a private network.
- Web pages cannot use the admin API: requests that carry an `Origin` header or a
  `Sec-Fetch-Site` other than `none` get `403`. This stops a page open in your browser
  from changing the config through a cross-site request or DNS rebinding.
- Response templates can echo request data. They are escaped by default and never
  evaluated, but do not route real customer data through chokepoint.

## Reporting a vulnerability

Please report security issues privately through
[GitHub security advisories](https://github.com/sezginacer/chokepoint/security/advisories/new)
rather than in a public issue.
