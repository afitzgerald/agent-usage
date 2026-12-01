PREFIX ?= $(HOME)/.local
LABEL := com.fitzgeraldweb.agent-usage
TARGET_DIR ?= target
BIN := $(TARGET_DIR)/release/agent-usage
INSTALLED := $(PREFIX)/bin/agent-usage
PLIST := $(HOME)/Library/LaunchAgents/$(LABEL).plist
LOG := $(HOME)/Library/Logs/agent-usage.log
DOMAIN := gui/$(shell id -u)
# Developer ID when that cert is installed, ad-hoc when it isn't.
ifeq ($(shell uname -s),Darwin)
export MACOSX_DEPLOYMENT_TARGET = 14.0
endif
IDENTITY ?= $(shell security find-identity -v -p codesigning 2>/dev/null \
	| rg -o -m1 'Developer ID Application: [^"]*')
IDENTITY := $(if $(IDENTITY),$(IDENTITY),-)

.PHONY: build selftest install uninstall run dist clean

build:
	cargo build --locked --release --target-dir "$(TARGET_DIR)"

selftest: build
	cargo test --locked --target-dir "$(TARGET_DIR)"
	"$(BIN)" --selftest

# Unloaded before the copy: overwriting the binary under a running job can get
# it killed mid-write for an invalid code signature.
install: build
	"$(BIN)" --selftest
	launchctl bootout $(DOMAIN)/$(LABEL) 2>/dev/null || true
	mkdir -p $(PREFIX)/bin $(dir $(PLIST)) $(dir $(LOG))
	cp "$(BIN)" $(INSTALLED)
	codesign --force --sign "$(IDENTITY)" --identifier $(LABEL) $(INSTALLED)
	sed -e 's|@BIN@|$(INSTALLED)|' -e 's|@LOG@|$(LOG)|' Resources/$(LABEL).plist > $(PLIST)
	launchctl bootstrap $(DOMAIN) $(PLIST)
	@echo "installed; first run writes $(HOME)/Library/Application Support/AgentUsage/usage.json"

uninstall:
	launchctl bootout $(DOMAIN)/$(LABEL) 2>/dev/null || true
	rm -f $(PLIST) $(INSTALLED)

# Runs the installed job now instead of waiting for the next interval.
run:
	launchctl kickstart $(DOMAIN)/$(LABEL)

# The release artifact the Homebrew formula installs: a universal binary signed
# like `install` signs it. Not notarized: brew downloads carry no quarantine flag and launchd
# never consults Gatekeeper. Runtime + timestamp anyway, so notarizing later is
# one notarytool call.
MAC_TARGETS := aarch64-apple-darwin x86_64-apple-darwin
dist:
	@[ "$(IDENTITY)" != "-" ] || { echo "dist needs a Developer ID Application cert"; exit 1; }
	cargo build --locked --release --target-dir "$(TARGET_DIR)" $(addprefix --target=,$(MAC_TARGETS))
	rm -rf dist && mkdir dist
	lipo -create $(foreach target,$(MAC_TARGETS),"$(TARGET_DIR)/$(target)/release/agent-usage") -output dist/agent-usage
	dist/agent-usage --selftest
	codesign --force --sign "$(IDENTITY)" --options runtime --timestamp --identifier $(LABEL) dist/agent-usage
	cd dist && zip -q agent-usage.zip agent-usage

clean:
	cargo clean --target-dir "$(TARGET_DIR)"
	rm -rf .build dist
