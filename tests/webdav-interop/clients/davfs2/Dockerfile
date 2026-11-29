FROM alpine:3.20
RUN apk add --no-cache davfs2 ca-certificates fuse
COPY run.sh /run.sh
ENTRYPOINT ["/bin/sh", "/run.sh"]
