//! Route permission contract for the per-run attachment manifest read
//! API (issue #1720): `GET /api/items/{item}/attachments`.

use spiral_cli::serve::route_permission;

#[test]
fn attachments_read_route_is_item_scoped_trace_read() -> Result<(), Box<dyn std::error::Error>> {
    let path = "/api/items/octo%2Fspiral%2355/attachments";
    let perm = route_permission("GET", path, "").ok_or("GET attachments route has a permission")?;
    assert_eq!(perm.action, "read");
    assert_eq!(perm.resource, "workitems");
    assert_eq!(perm.item.as_deref(), Some("octo/spiral#55"));
    assert!(!perm.stream);

    assert!(route_permission("GET", "/api/items//attachments", "").is_none());
    assert!(route_permission("POST", path, "").is_none());
    Ok(())
}
