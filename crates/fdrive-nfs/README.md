Serve a Filestash remote as an NFSv3 share, on top of the same cache/sync engine as the FUSE drive.

```
export FILESTASH_SERVER=https://demo.filestash.app
export FILESTASH_TOKEN=...
cargo run -p fdrive-nfs -- --listen 127.0.0.1:11111

sudo mount -o vers=3,nolock,port=11111,mountport=11111 127.0.0.1:/ /mnt/filestash
```

Add `actimeo=5` to see remote changes within 5s like the FUSE drive (the kernel default is up to 60s). Cache and journal live in `~/.local/share/filestash/nfs` (override with `--data`).
