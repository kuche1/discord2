# TODO

- use a config file for settings instead of env vars
- let the creator pick the room name when creating a room (instead of a random one)
- make the "Copy invite link" button less shit
- server remembers chat history
- folder upload: the browser zips the folder (keeping its structure) and uploads it as one .zip (drag & drop a folder, plus a "pick folder" option)
- uploaded files: automatic cleanup of old files and a limit on total disk space used
- speed limits for file upload/download, implemented in our server (not the reverse proxy):
  - per-client limit (bytes/sec) for upload and for download, plus max concurrent transfers per client
  - server-wide limit (bytes/sec) for all uploads and all downloads combined
  - implementation: token buckets; one per client and one global for each direction. The upload
    handler waits for tokens before writing each chunk to disk; downloads are served through a
    throttled body stream that waits for tokens before sending each chunk. A chunk needs tokens
    from both the client's bucket and the global bucket. Limits come from settings (see config file item).
  - "client" = member token for uploads, IP address for downloads (no token needed to download).
    Behind the reverse proxy, take the real IP from X-Forwarded-For, trusting it only when the
    request comes from the proxy's address.
