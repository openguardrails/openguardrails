.PHONY: ui ui-deps ui-check build run

UI_DIR := ui

# Install UI dependencies (only when node_modules is missing or the lockfile changed).
$(UI_DIR)/node_modules/.package-lock.json: $(UI_DIR)/package-lock.json
	cd $(UI_DIR) && npm ci --no-audit --no-fund

ui-deps: $(UI_DIR)/node_modules/.package-lock.json

# Build the Console into ui/dist (embedded into ogr-http at compile time).
ui: ui-deps
	cd $(UI_DIR) && npm run build

# Lint + tests for the Console.
ui-check: ui-deps
	cd $(UI_DIR) && npm run lint && npm test

# Gateway with the freshly built Console embedded.
build: ui
	cargo build -p ogr-http

run: ui
	cargo run -p ogr-http -- --port 8080 --log-style pretty

# ---------------------------------------------------------------- distribution
# Release archives: openguardrails-<target>.tar.gz containing
# openguardrails-<target>/{ogr-http,ogr,LICENSE,README.md}, plus SHA256SUMS.
# The npx launcher and scripts/install.sh download exactly these files.
#   make dist                     # Console + release build + archive for this host
#   OGR_DOWNLOAD_BASE_URL=file://$PWD/target/dist npx ./npx   # try the launcher against it
TARGET ?= $(shell rustc -vV 2>/dev/null | sed -n 's/^host: //p')
BIN_DIR ?= target/release
DIST ?= target/dist
PKG := openguardrails-$(TARGET)

.PHONY: dist package sums docker

package:
	@test -x $(BIN_DIR)/ogr-http && test -x $(BIN_DIR)/ogr || (echo "build ogr-http and ogr into $(BIN_DIR) first" && exit 1)
	rm -rf $(DIST)/$(PKG) && mkdir -p $(DIST)/$(PKG)
	cp $(BIN_DIR)/ogr-http $(BIN_DIR)/ogr LICENSE README.md $(DIST)/$(PKG)/
	tar -C $(DIST) -czf $(DIST)/$(PKG).tar.gz $(PKG)
	rm -rf $(DIST)/$(PKG)
	cd $(DIST) && { sha256sum $(PKG).tar.gz 2>/dev/null || shasum -a 256 $(PKG).tar.gz; } > $(PKG).tar.gz.sha256

sums:
	cd $(DIST) && cat openguardrails-*.tar.gz.sha256 > SHA256SUMS && cat SHA256SUMS

dist: ui
	cargo build --release --locked -p ogr-http -p ogr
	$(MAKE) package sums

docker:
	docker build -t openguardrails .
