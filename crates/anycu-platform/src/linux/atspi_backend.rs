use anycu_core::{Rect, UiNode, UiTree};
use zbus::{Connection, Proxy, zvariant::OwnedObjectPath};

use crate::PlatformError;

type ChildRef = (String, OwnedObjectPath);

async fn connect_a11y_bus() -> Result<Connection, PlatformError> {
    let session = Connection::session()
        .await
        .map_err(|e| PlatformError::Internal(format!("D-Bus session unavailable: {e}")))?;
    let proxy = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
        .await
        .map_err(|e| PlatformError::Internal(format!("AT-SPI2 Bus proxy failed: {e}")))?;
    let addr: String = proxy
        .call("GetAddress", &())
        .await
        .map_err(|e| PlatformError::Internal(format!("AT-SPI2 GetAddress failed: {e}")))?;
    zbus::connection::Builder::address(addr.as_str())
        .map_err(|e| PlatformError::Internal(e.to_string()))?
        .build()
        .await
        .map_err(|e| PlatformError::Internal(format!("AT-SPI2 connection failed: {e}")))
}

async fn read_node_recursive(
    conn: &Connection,
    dest: &str,
    path: &str,
    depth: usize,
    counter: &mut usize,
) -> Option<UiNode> {
    if *counter >= 1000 || depth > 10 {
        return None;
    }
    let acc = Proxy::new(conn, dest, path, "org.a11y.atspi.Accessible")
        .await
        .ok()?;
    let name = acc.get_property::<String>("Name").await.ok().filter(|s| !s.is_empty());
    let role = acc
        .call::<_, _, String>("GetRoleName", &())
        .await
        .unwrap_or_else(|_| "unknown".into());
    let desc = acc
        .get_property::<String>("Description")
        .await
        .ok()
        .filter(|s| !s.is_empty());

    let bounds = if let Ok(comp) = Proxy::new(conn, dest, path, "org.a11y.atspi.Component").await {
        comp.call::<_, _, (i32, i32, i32, i32)>("GetExtents", &(0u32,))
            .await
            .ok()
            .map(|(x, y, w, h)| Rect {
                x: f64::from(x),
                y: f64::from(y),
                width: f64::from(w.max(0)),
                height: f64::from(h.max(0)),
            })
    } else {
        None
    };

    let ref_id = format!("e{}", *counter);
    *counter += 1;

    let mut children = Vec::new();
    if let Ok(raw_children) = acc.call::<_, _, Vec<ChildRef>>("GetChildren", &()).await {
        for (c_dest, c_path) in raw_children.into_iter().take(64) {
            if *counter >= 1000 {
                break;
            }
            let target_dest = if c_dest.is_empty() { dest } else { c_dest.as_str() };
            if let Some(child) = Box::pin(read_node_recursive(
                conn,
                target_dest,
                c_path.as_str(),
                depth + 1,
                counter,
            ))
            .await
            {
                children.push(child);
            }
        }
    }

    Some(UiNode {
        ref_id,
        role,
        name,
        value: None,
        description: desc,
        url: None,
        identifier: None,
        placeholder: None,
        bounds,
        enabled: true,
        focused: false,
        checked: None,
        actions: Vec::new(),
        children,
        backend_key: Some(format!("{dest}|{path}")),
    })
}

pub async fn observe_atspi_tree(pid: u32) -> Result<UiTree, PlatformError> {
    let conn = connect_a11y_bus().await?;
    let reg = Proxy::new(
        &conn,
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/accessible/root",
        "org.a11y.atspi.Accessible",
    )
    .await
    .map_err(|e| PlatformError::Internal(e.to_string()))?;

    let apps: Vec<ChildRef> = reg
        .call("GetChildren", &())
        .await
        .map_err(|e| PlatformError::Internal(e.to_string()))?;

    let mut target_app: Option<ChildRef> = None;
    for (dest, path) in apps {
        if let Ok(app_proxy) = Proxy::new(&conn, dest.as_str(), path.as_str(), "org.a11y.atspi.Application").await
            && let Ok(app_pid) = app_proxy.get_property::<i32>("Id").await
            && app_pid > 0
        {
            // Also check D-Bus UnixProcessID when pid matches.
            let _ = app_pid;
        }
        let dbus_proxy = Proxy::new(&conn, "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus")
            .await
            .ok();
        if let Some(dp) = dbus_proxy
            && let Ok(bus_pid) = dp.call::<_, _, u32>("GetConnectionUnixProcessID", &(dest.as_str(),)).await
            && bus_pid == pid
        {
            target_app = Some((dest, path));
            break;
        }
    }

    let Some((dest, path)) = target_app else {
        return Ok(UiTree {
            title: String::new(),
            url: None,
            roots: Vec::new(),
        });
    };

    let mut counter = 1usize;
    let root = read_node_recursive(&conn, &dest, path.as_str(), 0, &mut counter).await;
    Ok(UiTree {
        title: root
            .as_ref()
            .and_then(|n| n.name.clone())
            .unwrap_or_default(),
        url: None,
        roots: root.into_iter().collect(),
    })
}

pub async fn perform_atspi_click(backend_key: &str) -> Result<(), PlatformError> {
    let Some((dest, path)) = backend_key.split_once('|') else {
        return Err(PlatformError::NotFound("invalid AT-SPI2 backend key".into()));
    };
    let conn = connect_a11y_bus().await?;
    let proxy = Proxy::new(&conn, dest, path, "org.a11y.atspi.Action")
        .await
        .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
    let ok: bool = proxy
        .call("DoAction", &(0i32,))
        .await
        .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
    if ok {
        Ok(())
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(
            "AT-SPI2 DoAction returned false".into(),
        ))
    }
}

pub async fn perform_atspi_set_value(backend_key: &str, value: &str) -> Result<(), PlatformError> {
    let Some((dest, path)) = backend_key.split_once('|') else {
        return Err(PlatformError::NotFound("invalid AT-SPI2 backend key".into()));
    };
    let conn = connect_a11y_bus().await?;
    let proxy = Proxy::new(&conn, dest, path, "org.a11y.atspi.EditableText")
        .await
        .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
    let ok: bool = proxy
        .call("SetTextContents", &(value,))
        .await
        .map_err(|e| PlatformError::BackgroundDeliveryUnsupported(e.to_string()))?;
    if ok {
        Ok(())
    } else {
        Err(PlatformError::BackgroundDeliveryUnsupported(
            "AT-SPI2 SetTextContents returned false".into(),
        ))
    }
}
