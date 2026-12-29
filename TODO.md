# TODO

- let the creator pick the room name when creating a room (instead of a random one)
- make the "Copy invite link" button less shit
- server remembers chat history
- folder upload: the browser zips the folder (keeping its structure) and uploads it as one .zip (drag & drop a folder, plus a "pick folder" option)
- uploaded files: automatic cleanup of old files and a limit on total disk space used
- speed limits for all network traffic, implemented in our server (not the reverse proxy):
  covers everything the server sends and receives: pages and static files, file uploads and
  downloads, WebSocket traffic (chat, presence, screen-share signaling), and any media we relay
  ourselves later (TURN/SFU; peer-to-peer WebRTC media never touches the server)
  - per-client limit (bytes/sec) for upload and for download, plus max concurrent connections
    and transfers per client
  - server-wide limit (bytes/sec) for all incoming and all outgoing traffic combined
  - implementation: token buckets; one per client and one global for each direction. Every chunk
    of data read or written needs tokens from both the client's bucket and the global bucket.
    - global: wrap each accepted TCP connection in a throttled reader/writer, so every byte
      (HTTP, WebSocket) is counted in one place
    - per client: behind the reverse proxy all TCP connections come from the proxy, so the client
      is only known after reading the request; apply per-client buckets at the request level:
      throttled request/response bodies for HTTP, and a throttled send/receive loop for WebSockets
  - "client" = the real IP address. Behind the reverse proxy, take it from X-Forwarded-For,
    trusting it only when the request comes from the proxy's address
  - limits come from settings in the config file
- fix ugly startup message "listening on http://0.0.0.0:8080 (max upload 100 MiB)"
