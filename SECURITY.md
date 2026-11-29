# Security policy

chokepoint is a **test tool**. Run it in test and staging environments only, never as a
public-facing service.

- The admin API (`/__admin/*`) has no authentication. Anyone who can reach the port can
  change the config. Keep it on a private network.
- Response templates can echo request data. They are escaped by default and never
  evaluated, but do not route real customer data through chokepoint.

## Reporting a vulnerability

Please report security issues privately through
[GitHub security advisories](https://github.com/sezginacer/chokepoint/security/advisories/new)
rather than in a public issue.
