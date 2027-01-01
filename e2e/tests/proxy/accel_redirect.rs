use std::{io::Write, path::Path};

use reqwest::{StatusCode, header};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt, TestcontainersError,
    core::{ContainerPort, Mount, WaitFor, wait::HttpWaitStrategy},
    runners::AsyncRunner,
};

const SAMPLE_CONTENT: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz\n";
const SECRET_CONTENT: &[u8] = b"top-secret-other-content\n";

async fn create_ferron_container(
    network: &str,
    hostname: &str,
    config_file: &Path,
    extra_mounts: &[(&Path, &str)],
) -> Result<ContainerAsync<GenericImage>, TestcontainersError> {
    let ferron_image = crate::common::build_ferron_image().await?;
    let mut container = ferron_image
        .with_exposed_port(ContainerPort::Tcp(80))
        .with_wait_for(WaitFor::Http(Box::new(
            HttpWaitStrategy::new("/")
                .with_port(ContainerPort::Tcp(80))
                .with_response_matcher(|_| true),
        )))
        .with_network(network)
        .with_hostname(hostname)
        .with_mount(Mount::bind_mount(
            config_file.to_string_lossy(),
            "/etc/ferron.conf",
        ));

    for (host_path, container_path) in extra_mounts {
        container = container.with_mount(Mount::bind_mount(
            host_path.to_string_lossy(),
            *container_path,
        ));
    }

    container.start().await
}

#[tokio::test]
async fn test_proxy_accel_redirect() {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let public_dir = crate::common::create_temp_dir();
    let protected_dir = crate::common::create_temp_dir();
    let other_dir = crate::common::create_temp_dir();

    crate::common::write_file(protected_dir.path().join("sample.txt"), SAMPLE_CONTENT).unwrap();
    crate::common::write_file(other_dir.path().join("secret.txt"), SECRET_CONTENT).unwrap();

    let mut config_a = crate::common::create_temp_file();
    let mut config_b = crate::common::create_temp_file();

    let network = "e2e-test-accel-redirect";

    // Ferron B: upstream simulator.
    // Guard `/named` with `if_not FROM_FALLBACK` so the second hop from `@fallback`
    // does not re-emit `X-Accel-Redirect` (which would loop to 500) or duplicate `Set-Cookie`.
    config_b
        .as_file_mut()
        .write_all(
            br#"
*:80 {
    match FROM_FALLBACK {
        request.header.x_from_fallback == "1"
    }

    if FROM_FALLBACK {
        status 200 {
            body "fallback:{{request.method}}:{{request.uri.path}}?{{request.uri.query}}"
        }
    }

    if_not FROM_FALLBACK {
        location "/named" {
            header +X-Accel-Redirect "@fallback?foo=bar"
            header +Set-Cookie "named=1; Path=/"
            status 200 {
                body "ignored"
            }
        }
    }

    location "/download" {
        header +X-Accel-Redirect "/protected/sample.txt"
        header +Content-Disposition "attachment; filename=\"report.txt\""
        header +Set-Cookie "dl=1; Path=/"
        header +Cache-Control "private, no-store"
        header +Content-Type "text/plain; charset=utf-8"
        status 200 {
            body "ignored"
        }
    }

    location "/traversal" {
        header +X-Accel-Redirect "/protected/../../etc/passwd"
        status 200 {
            body ""
        }
    }

    location "/unknown" {
        header +X-Accel-Redirect "/unregistered/file"
        status 200 {
            body ""
        }
    }

    location "/disabled" {
        header +X-Accel-Redirect "/protected/sample.txt"
        status 200 {
            body "passthrough"
        }
    }

    location "/restricted-ok" {
        header +X-Accel-Redirect "/protected/sample.txt"
        status 200 {
            body "ignored"
        }
    }

    location "/restricted-bad" {
        header +X-Accel-Redirect "/other/secret.txt"
        status 200 {
            body "ignored"
        }
    }
}
"#,
        )
        .unwrap();
    config_b.flush().unwrap();

    let _ferron_b = create_ferron_container(network, "ferron-b", config_b.path(), &[])
        .await
        .unwrap();

    // Ferron A: frontend with internal `accel_redirect` targets and per-location policies.
    config_a
        .as_file_mut()
        .write_all(
            br#"
*:80 {
    root "/var/www/public"

    accel_redirect "/protected" {
        root "/var/www/protected"
    }

    accel_redirect "/other" {
        root "/var/www/other"
    }

    accel_redirect "@fallback" {
        proxy "http://ferron-b:80" {
            request_header "X-From-Fallback" "1"
        }
    }

    location "/disabled" {
        proxy "http://ferron-b:80/disabled" {
            x_accel_redirect false
        }
    }

    location "/restricted-ok" {
        proxy "http://ferron-b:80/restricted-ok" {
            x_accel_redirect "/protected"
        }
    }

    location "/restricted-bad" {
        proxy "http://ferron-b:80/restricted-bad" {
            x_accel_redirect "/protected"
        }
    }

    proxy "http://ferron-b:80"
}
"#,
        )
        .unwrap();
    config_a.flush().unwrap();

    let ferron_a = create_ferron_container(
        network,
        "ferron-a",
        config_a.path(),
        &[
            (public_dir.path(), "/var/www/public"),
            (protected_dir.path(), "/var/www/protected"),
            (other_dir.path(), "/var/www/other"),
        ],
    )
    .await
    .unwrap();

    let port_a = ferron_a
        .get_host_port_ipv4(ContainerPort::Tcp(80))
        .await
        .unwrap();
    let base_url = format!("http://127.0.0.1:{port_a}");
    let client = reqwest::Client::new();

    // 1. Prefix internal redirect serves file, preserves safe headers, and strips X-Accel-Redirect.
    let response = client
        .get(format!("{base_url}/download"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(response.bytes().await.unwrap().as_ref(), SAMPLE_CONTENT);
    assert_eq!(
        headers
            .get(header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some("attachment; filename=\"report.txt\"")
    );
    assert_eq!(
        headers
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok()),
        Some("dl=1; Path=/")
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; charset=utf-8")
    );
    assert!(!headers.contains_key("x-accel-redirect"));

    // 2. Direct external access to an accel_redirect prefix is never matched.
    let response = client
        .get(format!("{base_url}/protected/sample.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 3. Range requests are honored on the internally served file.
    let response = client
        .get(format!("{base_url}/download"))
        .header(header::RANGE, "bytes=0-4")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes 0-4/37")
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"01234");

    // 4. POST is normalized to GET (body dropped) when serving the internal target.
    let response = client
        .post(format!("{base_url}/download"))
        .body("payload")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), SAMPLE_CONTENT);

    // 5. HEAD remains HEAD with Content-Length and an empty body.
    let response = client
        .head(format!("{base_url}/download"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("37")
    );
    assert!(response.bytes().await.unwrap().is_empty());

    // 6. Named target `@fallback?foo=bar` executes with the override query string and first-hop cookie.
    let response = client
        .get(format!("{base_url}/named"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(
        response.text().await.unwrap(),
        "fallback:GET:/named?foo=bar"
    );
    let cookies: Vec<&str> = headers
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(cookies, vec!["named=1; Path=/"]);
    assert!(!headers.contains_key("x-accel-redirect"));

    // 7. Path traversal fails closed with 502 Bad Gateway.
    let response = client
        .get(format!("{base_url}/traversal"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    // 8. Unregistered target fails closed with 502 Bad Gateway.
    let response = client
        .get(format!("{base_url}/unknown"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    // 9. `x_accel_redirect false` passes the upstream response and header through untouched.
    let response = client
        .get(format!("{base_url}/disabled"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(response.text().await.unwrap(), "passthrough");
    assert_eq!(
        headers
            .get("x-accel-redirect")
            .and_then(|v| v.to_str().ok()),
        Some("/protected/sample.txt")
    );

    // 10. Per-upstream allowlist permits `/protected` and rejects `/other` with 502 Bad Gateway.
    let response = client
        .get(format!("{base_url}/restricted-ok"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.bytes().await.unwrap().as_ref(), SAMPLE_CONTENT);

    let response = client
        .get(format!("{base_url}/restricted-bad"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}
