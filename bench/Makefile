SCRATCH ?= $(HOME)/.cache/agent-scratch/lumen/bench
BUILD   ?= $(SCRATCH)/build
MCC_SRC ?= $(SCRATCH)/moonlight-common-c
MCC_REV  = 10f876bf14af75a18e43d4ff71c3724139b466a2
WLR_XML ?= $(SCRATCH)/wlr-layer-shell-unstable-v1.xml
WLR_REV  = 1106a4a1c57562ddd438c547da4c0d6dc150d624
PRES_XML = /usr/share/wayland-protocols/stable/presentation-time/presentation-time.xml
XDG_XML  = /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml

CC      ?= gcc
CFLAGS  := -O2 -Wall -Wextra -std=gnu11
MCC_LIB := $(BUILD)/mcc/libmoonlight-common-c.a $(BUILD)/mcc/enet/libenet.a

PROTO_DIR := $(BUILD)/proto
PROTO_H   := $(PROTO_DIR)/wlr-layer-shell-unstable-v1-client-protocol.h \
             $(PROTO_DIR)/presentation-time-client-protocol.h \
             $(PROTO_DIR)/xdg-shell-client-protocol.h
PROTO_C   := $(PROTO_DIR)/wlr-layer-shell-unstable-v1-protocol.c \
             $(PROTO_DIR)/presentation-time-protocol.c \
             $(PROTO_DIR)/xdg-shell-protocol.c

.PHONY: all deps test clean

all: $(BUILD)/pattern $(BUILD)/probe $(BUILD)/test_barcode

deps:
	@mkdir -p "$(SCRATCH)"
	@if [ ! -d "$(MCC_SRC)" ]; then \
	  git clone --recursive https://github.com/moonlight-stream/moonlight-common-c.git "$(MCC_SRC)" && \
	  git -C "$(MCC_SRC)" checkout "$(MCC_REV)" && \
	  git -C "$(MCC_SRC)" submodule update --init --recursive; \
	fi
	@if [ ! -f "$(WLR_XML)" ]; then \
	  curl -fsSL -o "$(WLR_XML)" \
	    "https://gitlab.freedesktop.org/wlroots/wlr-protocols/-/raw/$(WLR_REV)/unstable/wlr-layer-shell-unstable-v1.xml"; \
	fi

$(BUILD)/mcc/libmoonlight-common-c.a: | deps
	cmake -S "$(MCC_SRC)" -B "$(BUILD)/mcc" -DBUILD_SHARED_LIBS=OFF -DCMAKE_BUILD_TYPE=Release
	cmake --build "$(BUILD)/mcc" -j$$(nproc)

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

$(BUILD)/probe: probe.c barcode.h $(BUILD)/mcc/libmoonlight-common-c.a
	@mkdir -p "$(BUILD)"
	$(CC) $(CFLAGS) -I. -I"$(MCC_SRC)/src" probe.c $(MCC_LIB) \
	  $$(pkg-config --cflags --libs libavcodec libavutil libcurl openssl opus) -lpthread -lm -o $@

$(BUILD)/test_barcode: test_barcode.c barcode.h
	@mkdir -p "$(BUILD)"
	$(CC) $(CFLAGS) -I. test_barcode.c -o $@

test: $(BUILD)/test_barcode
	"$(BUILD)/test_barcode"

clean:
	rm -rf "$(BUILD)"
