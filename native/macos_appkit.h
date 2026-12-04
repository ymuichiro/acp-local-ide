#ifndef ACP_MACOS_APPKIT_H
#define ACP_MACOS_APPKIT_H

#include <stddef.h>
#include <stdint.h>

typedef struct {
    const uint8_t *data;
    size_t length;
} AcpMacString;

typedef struct {
    uint8_t accent_present;
    uint8_t accent[3];
    uint8_t dark_present;
    uint8_t dark;
    uint8_t reduce_transparency;
    uint8_t increase_contrast;
} AcpMacAppearance;

typedef void (*AcpMacStringOutput)(void *context, AcpMacString value);
typedef void (*AcpMacChromeCompletion)(void *context, uint8_t success);
typedef void (*AcpMacContextRelease)(void *context);

uint8_t acp_mac_is_main_thread(void);
void acp_mac_home_directory(void *context, AcpMacStringOutput output);
AcpMacAppearance acp_mac_read_appearance(void);
/* Directory selection owns a new application loop in the one-shot child. File
   selection uses the existing loop. Returns 1 for a selection, 0 for cancellation,
   and -1 for an unavailable result. */
int32_t acp_mac_pick_path(AcpMacString message, uint8_t directory, void *context, AcpMacStringOutput output);
/* Takes ownership of context on every path. Returns 0 when scheduled, 1 when
   Chrome is absent, and 2 for an invalid URL. Completion can run on any thread. */
uint8_t acp_mac_open_chrome(AcpMacString address, void *context, AcpMacChromeCompletion completion,
                           AcpMacContextRelease release_context);

typedef struct {
    AcpMacString agent_title;
    AcpMacString runtime_title;
    uint8_t allow_browser;
    uint8_t is_candidate;
} AcpMacLauncherConfig;

typedef struct {
    void (*did_finish_launching)(void *context);
    void (*open_browser)(void *context);
    void (*choose_copilot)(void *context, uint8_t reset);
    uint8_t (*should_defer_termination)(void *context);
    void (*poll)(void *context, uint8_t modal);
} AcpMacLauncherCallbacks;

/* Runs AppKit on the main thread; callbacks stop before this function returns. */
void acp_mac_run_launcher(AcpMacLauncherConfig config, AcpMacLauncherCallbacks callbacks, void *context);
void acp_mac_set_agent_title(AcpMacString title);
void acp_mac_set_runtime_title(AcpMacString title);
void acp_mac_hide_reuse_warning(uint8_t hidden);
intptr_t acp_mac_show_alert(AcpMacString title, AcpMacString message, const AcpMacString *buttons, size_t count);
void acp_mac_abort_modal(void);
void acp_mac_terminate(void);
void acp_mac_reply_to_termination(void);

#endif
