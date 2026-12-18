# Client Routes (ScyllaDB Cloud Private Connectivity)

When connecting to clusters with ScyllaDB Cloud Private Connectivity, a
ScyllaDB Cloud feature provided using AWS PrivateLink or Google Cloud Private
Service Connect, nodes are not reachable at the addresses they advertise to
each other. Instead, each node is reachable
through a proxy endpoint stored in `system.client_routes`. The Client Routes
feature tells the driver to use these proxy endpoints.

## Overview

In a Client Routes connection:

1. Each proxy endpoint is identified by a non-empty **connection ID** assigned
   to the private connection by the cloud infrastructure.
2. Ordinary contact points remain required as bootstrap endpoints. On session
   startup, the driver queries `system.client_routes` and filters its rows by
   the configured connection IDs. The resulting hostname or IP address and port
   replace each node's otherwise unreachable advertised address.
3. The driver subscribes to `CLIENT_ROUTES_CHANGE` events. When the server
   reports a change, the driver reads the affected routes again and updates its
   routing. It also reads all routes again when it opens a new control
   connection, because it can miss events while it has none.

## Limitations

* Mixed direct and routed topologies are not supported. Every discovered node
  must be reachable through a configured Client Routes proxy and have a
  matching entry in `system.client_routes` for at least one configured
  connection ID.
* TLS is not supported in Client Routes mode:
  * If TLS is already configured with `cass_cluster_set_ssl()`, the
    `cass_cluster_add_client_routes_proxy*()` functions return
    `CASS_ERROR_LIB_BAD_PARAMS`.
  * If TLS is configured after a Client Routes proxy, the future returned by
    `cass_session_connect()` completes with `CASS_ERROR_LIB_BAD_PARAMS`.

## Prerequisites

Before configuring the driver, complete the private endpoint setup described in
[ScyllaDB Cloud Private Connectivity](../connectivity/client-routes.md). Obtain the
following values from that setup:

* One or more bootstrap contact points that the client can reach.
* Every connection ID that the client may use.

The client must also be able to resolve and reach the proxy endpoints returned
for those connection IDs. If it cannot use the hostnames stored in
`system.client_routes`, configure an override as described below.

## Basic usage

Configure the bootstrap contact points first, then add a Client Routes proxy.
The first added proxy enables Client Routes mode:

```c
CassCluster* cluster = cass_cluster_new();

/* A bootstrap endpoint supplied by the cloud setup. */
cass_cluster_set_contact_points(cluster, "bootstrap.example.com");

CassError rc = cass_cluster_add_client_routes_proxy(cluster, "connection-id");
if (rc != CASS_OK) {
  /* Handle error: Client Routes mode is not enabled. */
}

/* ... connect a session ... */

cass_cluster_free(cluster);
```

Always check the returned error before you connect a session. If the call fails,
the driver does not use that proxy. If no proxy is configured, the driver
connects to the advertised node addresses, as in a regular connection.

The contact points establish the initial connection and let the driver read
`system.client_routes`. They do not replace the proxy configuration, and proxy
hostnames do not replace the bootstrap contact points.

## Multiple connection IDs

If the deployment routes traffic through more than one proxy, such as one per
availability zone, call `cass_cluster_add_client_routes_proxy()` once for each
connection ID. Calls append proxy configurations:

```c
cass_cluster_add_client_routes_proxy(cluster, "connection-id-a");
cass_cluster_add_client_routes_proxy(cluster, "connection-id-b");
```

The driver considers table entries matching any configured connection ID when
it discovers routes.

## Overriding the hostname

By default, the driver uses the proxy hostname stored in
`system.client_routes`. Only some network topologies need a different one. For
them, use `cass_cluster_add_client_routes_proxy_with_hostname_override()`:

```c
cass_cluster_add_client_routes_proxy_with_hostname_override(cluster,
                                                            "connection-id",
                                                            "proxy.example.com");
```

An IP address can also be used as the override:

```c
cass_cluster_add_client_routes_proxy_with_hostname_override(cluster,
                                                            "connection-id",
                                                            "192.0.2.10");
```

The override must not be `NULL` or empty. To use the hostname from
`system.client_routes`, call `cass_cluster_add_client_routes_proxy()` instead.

## Strings with explicit lengths

Each function has an `_n` variant for strings with known lengths, or strings
that are not null-terminated:

```c
const char connection_id[] = "connection-id";
const char hostname_override[] = "proxy.example.com";

cass_cluster_add_client_routes_proxy_n(cluster,
                                       connection_id,
                                       sizeof(connection_id) - 1);

cass_cluster_add_client_routes_proxy_with_hostname_override_n(
    cluster,
    connection_id,
    sizeof(connection_id) - 1,
    hostname_override,
    sizeof(hostname_override) - 1);
```

## Differences from a regular connection

In a regular connection, the driver connects to discovered nodes at their
advertised addresses. In Client Routes mode, it replaces those addresses with
the proxy routes discovered in `system.client_routes` and keeps those routes
up to date.

Other supported cluster settings remain usable, including
[authentication](../security/authentication.md), compression,
[execution profiles](execution-profiles.md), and timeouts. The TLS exception
and the requirement not to mix routed and direct nodes are described in
[Limitations](#limitations).

## Shard awareness

Advanced shard awareness stays enabled in Client Routes mode, as in a regular
connection. With advanced shard awareness, the driver selects a source port
so that the node assigns a specific shard to the connection. In Client Routes
mode, such connections go to the node's proxy endpoint from
`system.client_routes`. They reach the requested shard only if the private
endpoint forwards the source port to the node's shard-aware port, for example
with Proxy Protocol v2.

If the endpoint does not forward the source port, connections land on other
shards. The driver detects this, logs a warning and lets the node choose the
shard.

Basic shard awareness (sending each request to the correct shard) works in
both cases. For more information, see the Shard-Awareness section of
[Load balancing](load-balancing.md).
