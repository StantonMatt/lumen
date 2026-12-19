SCRATCH ?= $(HOME)/.cache/agent-scratch/lumen/bench
BUILD   ?= $(SCRATCH)/build
WLR_XML ?= $(SCRATCH)/wlr-layer-shell-unstable-v1.xml
WLR_REV  = 1106a4a1c57562ddd438c547da4c0d6dc150d624
PRES_XML = /usr/share/wayland-protocols/stable/presentation-time/presentation-time.xml
XDG_XML  = /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml

CC      ?= gcc
CFLAGS  := -O2 -Wall -Wextra -std=gnu11

PROTO_DIR := $(BUILD)/proto
PROTO_H   := $(PROTO_DIR)/wlr-layer-shell-unstable-v1-client-protocol.h \
             $(PROTO_DIR)/presentation-time-client-protocol.h \
             $(PROTO_DIR)/xdg-shell-client-protocol.h
PROTO_C   := $(PROTO_DIR)/wlr-layer-shell-unstable-v1-protocol.c \
             $(PROTO_DIR)/presentation-time-protocol.c \
             $(PROTO_DIR)/xdg-shell-protocol.c

.PHONY: all deps test clean

all: $(BUILD)/pattern $(BUILD)/probe $(BUILD)/test_barcode

deps: $(WLR_XML)

$(WLR_XML):
	@mkdir -p "$(dir $@)"
	curl -fsSL -o "$@" \
	  "https://gitlab.freedesktop.org/wlroots/wlr-protocols/-/raw/$(WLR_REV)/unstable/wlr-layer-shell-unstable-v1.xml"

$(PROTO_DIR)/wlr-layer-shell-unstable-v1-client-protocol.h: $(WLR_XML)
	@mkdir -p "$(PROTO_DIR)"
	wayland-scanner client-header $< $@

$(PROTO_DIR)/wlr-layer-shell-unstable-v1-protocol.c: $(WLR_XML)
	@mkdir -p "$(PROTO_DIR)"
	wayland-scanner private-code $< $@

$(PROTO_DIR)/presentation-time-client-protocol.h: $(PRES_XML)
	@mkdir -p "$(PROTO_DIR)"
	wayland-scanner client-header $< $@

$(PROTO_DIR)/presentation-time-protocol.c: $(PRES_XML)
	@mkdir -p "$(PROTO_DIR)"
	wayland-scanner private-code $< $@

$(PROTO_DIR)/xdg-shell-client-protocol.h: $(XDG_XML)
	@mkdir -p "$(PROTO_DIR)"
	wayland-scanner client-header $< $@

$(PROTO_DIR)/xdg-shell-protocol.c: $(XDG_XML)
	@mkdir -p "$(PROTO_DIR)"
	wayland-scanner private-code $< $@

$(BUILD)/pattern: pattern.c barcode.h $(PROTO_H) $(PROTO_C)
	@mkdir -p "$(BUILD)"
	$(CC) $(CFLAGS) -I. -I"$(PROTO_DIR)" pattern.c $(PROTO_C) \
	  $$(pkg-config --cflags --libs wayland-client) -lm -o $@

$(BUILD)/probe: probe.c barcode.h
	@mkdir -p "$(BUILD)"
	$(CC) $(CFLAGS) -I. probe.c \
	  $$(pkg-config --cflags --libs libavcodec libavutil) -o $@

$(BUILD)/test_barcode: test_barcode.c barcode.h
	@mkdir -p "$(BUILD)"
	$(CC) $(CFLAGS) -I. test_barcode.c -o $@

test: $(BUILD)/test_barcode
	"$(BUILD)/test_barcode"

clean:
	rm -rf "$(BUILD)"
