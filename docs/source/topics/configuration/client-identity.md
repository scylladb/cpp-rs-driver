# Client Configuration

Client configuration allows an application to provide additional metadata to
the cluster which can be useful for troubleshooting and performing diagnostics.
In addition to the optional application metadata, the driver automatically
sends to the cluster:

- the driver's name and version,
- a session ID.

## Application Options (Optional)

Application name and version metadata can be provided to the cluster during
configuration. This information can be used to isolate specific applications on
the server-side when troubleshooting or performing diagnostics on clusters that
support multiple applications.

```c
CassCluster* cluster = cass_cluster_new();

/* Assign a name for the application connecting to the cluster */
cass_cluster_set_application_name(cluster, "Application Name");

/* Assign a version for the application connecting to the cluster */
cass_cluster_set_application_version(cluster, "1.0.0");

/* ... */

cass_cluster_free(cluster);
```

## Client Identification

Two identifiers (UUIDs) can identify the connections of a client server-side.
The driver sends them in the CQL STARTUP message, and ScyllaDB shows them in
`system.clients.client_options`:

- `CLIENT_ID` identifies the application. Only the application can set it.
- `SESSION_ID` identifies one connected session. The driver makes it, and the
  application cannot set it.

### Client ID

An application can set a client ID to identify its connections server-side. The
driver sends the client ID to the server in the `CLIENT_ID` option:

```c
CassCluster* cluster = cass_cluster_new();

/* Set the client ID of the application */
CassUuid client_id;
cass_uuid_from_string("550e8400-e29b-41d4-a716-446655440000", &client_id);
cass_cluster_set_client_id(cluster, client_id);

/* ... */

cass_cluster_free(cluster);
```

All sessions that connect with this cluster have the same client ID. To read the
client ID of a session, use the following function:

```c
CassUuid client_id = cass_session_get_client_id(session);
```

By default, no client ID is set. In this case, the driver does not send
`CLIENT_ID`, and `cass_session_get_client_id()` returns a zero UUID.

**Note**: The session takes the client ID of the cluster each time that it
          connects. So the client ID can change if the session connects again
          with a different cluster object.

**Note**: The legacy ScyllaDB CPP Driver generates a random client ID for each
          session by default. This driver does not, because the client ID
          belongs to the application. To identify a session, use its session ID.

### Session ID

Each time that a session connects, the driver makes a new random session ID.
Each connection of the session sends it in the `SESSION_ID` option. So you can
use the session ID to find all connections of one session in `system.clients`.

The session has a session ID only while it is connected:

```c
CassUuid session_id;

/* Read the session ID of a connected session */
if (cass_session_get_session_id(session, &session_id) == CASS_OK) {
  char session_id_str[CASS_UUID_STRING_LENGTH];
  cass_uuid_string(session_id, session_id_str);
  printf("Session ID: %s\n", session_id_str);
}
```

For a session that is not connected, `cass_session_get_session_id()` returns
`CASS_ERROR_LIB_NO_HOSTS_AVAILABLE`. The function does not wait for a connect or
a close that is in progress, so wait for the future first.
