# The runner image (issue #197): the runtime base carries the agent
# SDK and its dependency tree, copied in at build time and pinned by
# scripts/images/sdk-pin.toml. The image serves the hosted fleet's
# work; nothing on it is downloaded at run start — a run's first fetch
# attempt is the offline smoke check's failure (issue #197).
#
# The build path (scripts/images/build_runner_image.sh) renders this
# definition with the pin resolved out of sdk-pin.toml and, after the
# build, runs scripts/images/offline_smoke.sh INSIDE the image with
# networking disabled: only an image that passes that check on every
# required architecture is fleet-eligible (issue #197's qualification
# contract, scripts/images/qualify_runner_image.sh).
#
# Build args (always provided by build_runner_image.sh):
#   BASE_REF       the base image reference with the floating minor
#                  tag (`repo:1.9`) — never an exact patch
#   SDK_VERSION    the exact baked-in SDK version (`1.0.0`)
#   SDK_ROOT       the staged directory inside the build context: the
#                  SDK plus its dependency tree, the bake's `deps/`
#                  tree (see scripts/images/sdk-pin.toml)

FROM ${BASE_REF}

# The exact SDK pin, stamped so the image can always name its own
# provenance and the offline smoke check can verify the bake.
ENV SPIRAL_SDK_NAME=${SDK_NAME} \
    SPIRAL_SDK_VERSION=${SDK_VERSION} \
    SPIRAL_SDK_ROOT=/opt/spiral/sdk \
    # The offline contract (issue #197): the SDK's loader counts any
    # fetch attempt instead of performing it; the smoke check reads
    # the count and fails the image on any attempt at all.
    SPIRAL_SDK_OFFLINE=1

# The host log export's dedicated ops-agent config (issue #194),
# staged BEFORE any runner binary bit: provisioning sets the logging
# agent up from this file first, so early boot output is captured by
# the time the runner itself lands (issue #194, pitfall 2 at the
# artifact level — a regression test pins the order).
COPY log-export.toml /opt/spiral/log-export.toml

# The staged SDK and its dependency tree, baked in (issue #197).
COPY sdk/ /opt/spiral/sdk/
COPY deps/ /opt/spiral/sdk/deps/

# The offline smoke check, shipped with the image (issue #197): the
# same script the build runs inside the image, the fleet can re-run at
# any time.
COPY smoke/ /opt/spiral/smoke/
