---
title: "Configuration: routing and URL processing"
description: "Request matching, conditional configuration, error handling, and URL redirects."
---

These directives control host, `location`, and conditional matching inside host blocks. The `http-server` module's radix tree resolver processes them.

> [!info]
> For the full request order, see [Request pipeline order](/docs/configuration/fundamentals/request-pipeline). Ferron resolves host, `location`, and `if` blocks once per request, before any pipeline stage runs.

## Path matching

`location <path: string>` matches a path prefix. `/api` matches `/api` and `/api/...`. Longer matches are more specific. When the block matches, Ferron automatically rewrites the URL to remove the base URL, so `/api/users` becomes `/users` for a `/api` location. Default: not configured.

```ferron
example.com {
    location /api {
        # Configuration for /api paths
    }
}
```

- Matching is prefix-based and the most specific location wins.
- Matching a location also strips its prefix from the URL.
- Ferron supports prefixes only. There is no regex form such as `location ~`. Use a `match` block with `if` or `if_not` for pattern routing. See [Conditionals and variables](/docs/configuration/fundamentals/conditionals).
- Ferron selects the `location` block once, on the original URL, before pipeline stages run. A later `rewrite` does not move the request to a different `location` block. See [Request pipeline order](/docs/configuration/fundamentals/request-pipeline).

## Inheritance

A `location` block inherits directives from the enclosing host block and from global defaults. When the same directive appears at both levels, the `location` value wins for requests in that block. The same rule applies to `if` and `if_not` blocks nested in a host or `location` block.

These handler and backend selectors are host-isolated: `proxy`, `fcgi`, `cgi`, `scgi`, `forward_proxy`, `root`, `index`, `basic_auth`, and related static-file tunables. They inherit from global defaults and from the enclosing named host into its `location` blocks. A named host does not inherit them from the wildcard `*` host.

## Conditional matching

### `if`

`if <matcher-name: string>` applies the nested block when the named matcher evaluates to true. Default: not configured.

### `if_not`

`if_not <matcher-name: string>` applies the nested block when the named matcher evaluates to false. Default: not configured.

```ferron
example.com {
    match api_request {
        request.uri.path ~ r"^/api(?:$|/)"
    }

    if api_request {
        # Applied when api_request matcher passes
    }

    if_not api_request {
        # Applied when api_request matcher fails
    }
}
```

> [!info]
> For named matcher syntax and available variables, see [Conditionals and variables](/docs/configuration/fundamentals/conditionals).

## Error handling

`handle_error [status: integer]` associates a nested block with an error code. With no code, it associates the block with the default error case. Default: not configured.

```ferron
example.com {
    handle_error 404 {
        # Custom handling for 404 errors
    }
}
```

## URL redirects

`trailing_slash_redirect [bool: boolean]` enables automatic 301 redirects from a directory path without a trailing slash to the same path with one. When omitted, the value is `true`.

> [!note]
> Host isolation: a named host does not inherit `trailing_slash_redirect` from the wildcard `*` host. It inherits from global defaults. A `location` block inherits it from its own host.

```ferron
example.com {
    root /srv/www/example
    trailing_slash_redirect
}
```

- The redirect applies only when the resolved request path maps to a directory on the filesystem.
- Ferron preserves query strings. For example, `/blog?foo=bar` becomes `/blog/?foo=bar`.
- The redirect keeps relative links in directory-served pages correct and helps SEO consistency.

## Internal redirects

`accel_redirect <prefix|@name> { ... }` defines a non-public target block for `X-Accel-Redirect` internal redirects from trusted upstreams (`proxy`, `fcgi`/`fcgi_php`, `scgi`, and `cgi`). Default: not configured.

> [!note]
> Forward proxy (`forward_proxy` / `fproxy`) and forwarded authentication (`auth_to` / `fauth`) never honor `X-Accel-Redirect`.

```ferron
example.com {
    accel_redirect "/protected" {
        root /srv/protected
    }

    accel_redirect "@fallback" {
        root /srv/fallback
    }

    location /download {
        proxy http://127.0.0.1:8080
    }
}
```

### Target syntax

The single argument must be a plain string. Ferron does not support interpolation, leading or trailing whitespace, ASCII control characters, or a query string (`?`) here.

- **Prefix targets** start with `/` (for example, `"/protected"`). Ferron matches prefixes on path segment boundaries, and the longest matching prefix wins. Like `location`, Ferron strips the matched prefix before the target block runs. An internal redirect to `/protected/reports/q1.pdf` resolves `/reports/q1.pdf` under the target block's `root`.
- **Named targets** start with `@` and a non-empty name without `/`, `\`, or whitespace (for example, `"@fallback"`). Ferron matches named targets only by `@name` and keeps the original request path for nested directives and conditionals.

`accel_redirect` blocks are non-public. External client requests never match them.

### Scoping and isolated inheritance

- Place `accel_redirect` inside a host, `location`, or conditional (`if` / `if_not`) block. Ferron rejects it in the bare global `{ ... }` block.
- Inner scopes inherit outer `accel_redirect` targets from their enclosing host and can override a target with the same prefix or `@name`. Sibling scopes (such as `/app-a` and `/app-b`) do not share targets.
- Named hosts do not inherit `accel_redirect` targets from the wildcard `*` host.
- When a target block runs, it inherits global defaults only. It does **not** inherit parent host or `location` directives such as `proxy`, `fcgi`, `scgi`, `cgi`, `root`, `rewrite`, `basic_auth`, `auth_to`, or `rate_limit`.

```ferron
example.com {
    accel_redirect "/protected" {
        root /srv/protected/default
    }

    location /app-a {
        accel_redirect "/protected" {
            root /srv/protected/app-a
        }

        proxy {
            upstream http://127.0.0.1:8081
            x_accel_redirect "/protected"
        }
    }

    location /app-b {
        proxy {
            upstream http://127.0.0.1:8082
            x_accel_redirect false
        }
    }
}
```

### Fail-closed behavior and errors

- **Inert by default**: Ferron ignores `X-Accel-Redirect` when no target is in scope or when `x_accel_redirect false` applies. It passes the upstream response through unchanged.
- **Invalid or disallowed targets return `502 Bad Gateway`**: Ferron rejects empty, non-UTF-8, malformed, unmatched, or disallowed targets, plus paths with backslashes or traversal segments. Ferron checks `x_accel_redirect` allowlists after path canonicalization. Paths like `/allowed/../other/secret` cannot bypass `/allowed`.
- **Loop limit returns `500 Internal Server Error`**: targets may chain up to `10` internal redirect hops per request. Exceeding `10` hops returns `500 Internal Server Error`.
- **Timeout**: the request pipeline timeout applies across the redirect chain. If no time remains, Ferron returns `408 Request Timeout`.

Ferron emits a validation best-practice warning for duplicate `accel_redirect` targets in the same block.

### Preserved headers

Ferron copies only a safe subset of headers from the upstream response onto the final target response. It excludes `X-Accel-Redirect`, entity-specific headers (`Content-Length`, `Content-Encoding`, `Content-Range`, `ETag`, `Last-Modified`, `Transfer-Encoding`, `Location`), hop-by-hop headers, and other `X-Accel-*` control headers.

| Category       | Headers                                                        | Applied on                                                                                                                               |
| -------------- | -------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| Metadata       | `Cache-Control`, `Expires`, `X-Accel-Buffering`                | `2xx` and `304 Not Modified`                                                                                                             |
| Cookies        | `Set-Cookie` (multi-value)                                     | `2xx` and `304 Not Modified`. Ferron appends values across chained hops.                                                                 |
| Representation | `Content-Type`, `Content-Disposition`, `Accept-Ranges`         | `2xx` only (not `304 Not Modified`, `4xx`, or `5xx`). On `206 Partial Content`, Ferron keeps an existing `multipart/byteranges` `Content-Type`. |

On `4xx`, `5xx`, and any status other than `2xx` or `304 Not Modified`, Ferron skips all preserved headers, including metadata headers and `Set-Cookie`. Across chained hops, later single-value preserved headers overwrite earlier values. Ferron appends `Set-Cookie` headers from every hop.

### Method normalization and query strings

- `HEAD` requests remain `HEAD`. For all other methods, Ferron changes the method to `GET` and drops the request body. It also strips request `Content-Length`, `Content-Type`, and `Transfer-Encoding` headers.
- If the `X-Accel-Redirect` value includes a query string (for example, `/protected/file.bin?v=2` or `@fallback?mode=raw`), Ferron uses that query string. Otherwise, Ferron keeps the original request's query string.

### Per-upstream policy

Trusted upstreams accept an `x_accel_redirect` subdirective to disable or restrict internal redirects:

- Omitted, `x_accel_redirect`, or `x_accel_redirect true`: allow any in-scope `accel_redirect` target (inert when no targets exist).
- `x_accel_redirect false`: ignore `X-Accel-Redirect` from this upstream even when targets exist.
- `x_accel_redirect <prefix|@name>...`: restrict this upstream to the listed path prefixes or `@name` targets.

See [Reverse proxying](/docs/configuration/proxy/reverse-proxy#internal-redirects), [FastCGI support](/docs/configuration/content/fastcgi#x_accel_redirect), [SCGI support](/docs/configuration/content/scgi#x_accel_redirect), and [CGI support](/docs/configuration/content/cgi#x_accel_redirect).
