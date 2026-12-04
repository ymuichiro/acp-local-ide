#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <Foundation/Foundation.h>
#include <dispatch/dispatch.h>
#include <math.h>

#include "macos_appkit.h"

static NSString *StringFromRust(AcpMacString input) {
    return [[NSString alloc] initWithBytes:input.data length:input.length encoding:NSUTF8StringEncoding];
}

static BOOL SendString(NSString *string, void *context, AcpMacStringOutput output) {
    if (string == nil) {
        return NO;
    }
    NSData *utf8 = [string dataUsingEncoding:NSUTF8StringEncoding];
    if (utf8 == nil) {
        return NO;
    }
    output(context, (AcpMacString){.data = utf8.bytes, .length = utf8.length});
    return YES;
}

// Keep the existing bring-to-front behavior on macOS versions that support it.
static void ActivateApp(NSApplication *app) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    [app activateIgnoringOtherApps:YES];
#pragma clang diagnostic pop
}

uint8_t acp_mac_is_main_thread(void) {
    return [NSThread isMainThread];
}

void acp_mac_home_directory(void *context, AcpMacStringOutput output) {
    @autoreleasepool {
        SendString(NSHomeDirectory(), context, output);
    }
}

static uint8_t ColorByte(CGFloat component) {
    return (uint8_t)lround(fmin(fmax(component, 0.0), 1.0) * 255.0);
}

AcpMacAppearance acp_mac_read_appearance(void) {
    @autoreleasepool {
        __block AcpMacAppearance result = {0};
        NSAppearance *appearance = [NSApplication sharedApplication].effectiveAppearance;
        [appearance performAsCurrentDrawingAppearance:^{
            NSColor *color = [NSColor.controlAccentColor colorUsingColorSpace:NSColorSpace.sRGBColorSpace];
            if (color != nil) {
                result.accent_present = 1;
                result.accent[0] = ColorByte(color.redComponent);
                result.accent[1] = ColorByte(color.greenComponent);
                result.accent[2] = ColorByte(color.blueComponent);
            }
        }];
        NSAppearanceName match = [appearance bestMatchFromAppearancesWithNames:@[NSAppearanceNameAqua, NSAppearanceNameDarkAqua]];
        result.dark_present = match != nil;
        result.dark = [match isEqualToString:NSAppearanceNameDarkAqua];
        NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
        result.reduce_transparency = workspace.accessibilityDisplayShouldReduceTransparency;
        result.increase_contrast = workspace.accessibilityDisplayShouldIncreaseContrast;
        return result;
    }
}

static int32_t PickerResult(NSModalResponse response, NSString *path, void *context, AcpMacStringOutput output) {
    if (response == NSModalResponseCancel) {
        return 0;
    }
    return response == NSModalResponseOK && SendString(path, context, output) ? 1 : -1;
}

static int32_t RunPicker(NSApplication *app, NSString *prompt, BOOL directory,
                         NSRunningApplication *previousApplication, void *context, AcpMacStringOutput output) {
    NSApplicationActivationPolicy policy = app.activationPolicy;
    NSWindow *previousWindow = app.keyWindow;
    if (policy == NSApplicationActivationPolicyProhibited) {
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];
    }
    NSOpenPanel *panel = [NSOpenPanel openPanel];
    panel.message = prompt;
    panel.canChooseFiles = !directory;
    panel.canChooseDirectories = directory;
    panel.allowsMultipleSelection = NO;
    if (directory) {
        panel.canCreateDirectories = YES;
    }
    panel.level = CGShieldingWindowLevel();
    ActivateApp(app);
    NSModalResponse response = [panel runModal];
    // Capture the chosen URL while the panel still owns its selection.
    NSString *path = response == NSModalResponseOK ? panel.URL.path : nil;
    [panel orderOut:nil];
    if (previousWindow != nil) {
        [previousWindow makeKeyAndOrderFront:nil];
    }
    if (previousApplication != nil && app.isActive &&
        previousApplication.processIdentifier != NSRunningApplication.currentApplication.processIdentifier) {
        // Return focus only while it still belongs to this app. Respect a manual app switch.
        [previousApplication activateWithOptions:0];
    }
    if (app.activationPolicy != policy) {
        [app setActivationPolicy:policy];
    }
    return PickerResult(response, path, context, output);
}

@interface AcpWorkspacePickerDelegate : NSObject <NSApplicationDelegate>
@property(nonatomic, copy) void (^pick)(void);
@end

@implementation AcpWorkspacePickerDelegate
- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    void (^pick)(void) = self.pick;
    if (pick == nil) {
        return;
    }
    self.pick = nil;
    pick();
    NSApplication *app = notification.object;
    // Let run finish dispatching launch and enter its outer loop before stopping
    // it. An AppKit event wakes the loop so Rust can write the picker response.
    dispatch_async(dispatch_get_main_queue(), ^{
        [app stop:nil];
        NSEvent *wake = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
                                      modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0];
        [app postEvent:wake atStart:YES];
    });
}
@end

int32_t acp_mac_pick_path(AcpMacString message, uint8_t directory, void *context, AcpMacStringOutput output) {
    @autoreleasepool {
        NSString *prompt = StringFromRust(message);
        if (prompt == nil) {
            return -1;
        }
        NSApplication *app = NSApplication.sharedApplication;
        // AppKit launch can make the child active before the panel is shown.
        NSRunningApplication *previousApplication = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (directory == 0) {
            return RunPicker(app, prompt, NO, previousApplication, context, output);
        }
        // Directory picking runs in a one-shot child. File picking runs in the
        // existing launcher and must not replace its delegate or run loop.
        if (app.isRunning || app.delegate != nil || ![app setActivationPolicy:NSApplicationActivationPolicyAccessory]) {
            return -1;
        }
        __block int32_t result = -1;
        AcpWorkspacePickerDelegate *delegate = [[AcpWorkspacePickerDelegate alloc] init];
        delegate.pick = ^{
            result = RunPicker(app, prompt, YES, previousApplication, context, output);
        };
        app.delegate = delegate;
        [app run];
        app.delegate = nil;
        delegate.pick = nil;
        return result;
    }
}

// The copied AppKit block retains this holder. Letting AppKit discard the block
// releases Rust's state even when it never reports a completion.
@interface AcpChromeRequest : NSObject {
    void *_context;
    AcpMacChromeCompletion _completion;
    AcpMacContextRelease _releaseContext;
}
- (instancetype)initWithContext:(void *)context completion:(AcpMacChromeCompletion)completion
                 releaseContext:(AcpMacContextRelease)releaseContext;
- (void)finish:(BOOL)success;
@end

@implementation AcpChromeRequest
- (instancetype)initWithContext:(void *)context completion:(AcpMacChromeCompletion)completion
                 releaseContext:(AcpMacContextRelease)releaseContext {
    self = [super init];
    if (self != nil) {
        _context = context;
        _completion = completion;
        _releaseContext = releaseContext;
    } else {
        releaseContext(context);
    }
    return self;
}

- (void)finish:(BOOL)success {
    AcpMacChromeCompletion completion;
    @synchronized (self) {
        completion = _completion;
        _completion = NULL;
    }
    if (completion != NULL) {
        completion(_context, success);
    }
}

- (void)dealloc {
    _releaseContext(_context);
}
@end

uint8_t acp_mac_open_chrome(AcpMacString address, void *context, AcpMacChromeCompletion completion,
                           AcpMacContextRelease release_context) {
    @autoreleasepool {
        AcpChromeRequest *request = [[AcpChromeRequest alloc] initWithContext:context completion:completion
                                                             releaseContext:release_context];
        NSWorkspace *workspace = NSWorkspace.sharedWorkspace;
        NSURL *chrome = [workspace URLForApplicationWithBundleIdentifier:@"com.google.Chrome"];
        if (chrome == nil) {
            return 1;
        }
        NSString *value = StringFromRust(address);
        NSURL *url = value != nil ? [NSURL URLWithString:value] : nil;
        if (url == nil || request == nil) {
            return 2;
        }
        NSWorkspaceOpenConfiguration *configuration = [NSWorkspaceOpenConfiguration configuration];
        configuration.addsToRecentItems = NO;
        [workspace openURLs:@[url] withApplicationAtURL:chrome configuration:configuration
          completionHandler:^(NSRunningApplication *application, NSError *error) {
            [request finish:application != nil && error == nil];
        }];
        return 0;
    }
}

@interface AcpMacLauncherDelegate : NSObject <NSApplicationDelegate> {
    void *_context;
    AcpMacLauncherCallbacks _callbacks;
    NSString *_initialAgentTitle;
    NSString *_initialRuntimeTitle;
    BOOL _allowBrowser;
    BOOL _candidate;
    NSTimer *_workerTimer;
    NSTimer *_modalTimer;
}
@property(nonatomic, strong) NSMenuItem *agentItem;
@property(nonatomic, strong) NSMenuItem *runtimeItem;
@property(nonatomic, strong) NSMenuItem *reuseWarningItem;
- (instancetype)initWithConfig:(AcpMacLauncherConfig)config callbacks:(AcpMacLauncherCallbacks)callbacks
                       context:(void *)context;
- (void)detach;
@end

@implementation AcpMacLauncherDelegate
- (instancetype)initWithConfig:(AcpMacLauncherConfig)config callbacks:(AcpMacLauncherCallbacks)callbacks
                       context:(void *)context {
    self = [super init];
    if (self != nil) {
        _context = context;
        _callbacks = callbacks;
        _initialAgentTitle = StringFromRust(config.agent_title);
        _initialRuntimeTitle = config.runtime_title.length == 0 ? nil : StringFromRust(config.runtime_title);
        _allowBrowser = config.allow_browser != 0;
        _candidate = config.is_candidate != 0;
    }
    return self;
}

- (void)addAction:(SEL)action title:(NSString *)title key:(NSString *)key toMenu:(NSMenu *)menu {
    NSMenuItem *item = [menu addItemWithTitle:title action:action keyEquivalent:key];
    item.target = self;
}

- (NSMenuItem *)addStatus:(NSString *)title toMenu:(NSMenu *)menu {
    NSMenuItem *item = [menu addItemWithTitle:title action:NULL keyEquivalent:@""];
    item.enabled = NO;
    return item;
}

- (void)applicationDidFinishLaunching:(NSNotification *)notification {
    NSApplication *app = NSApplication.sharedApplication;
    NSMenu *menu = [[NSMenu alloc] initWithTitle:@""];
    NSMenuItem *root = [[NSMenuItem alloc] initWithTitle:@"" action:NULL keyEquivalent:@""];
    NSMenu *appMenu = [[NSMenu alloc] initWithTitle:@""];
    if (_allowBrowser) {
        [self addAction:@selector(openBrowser:) title:@"Chrome で開く" key:@"o" toMenu:appMenu];
    }
    [self addAction:@selector(chooseCopilot:) title:@"Copilot CLI の実行ファイルを選択…" key:@"" toMenu:appMenu];
    [self addAction:@selector(resetCopilot:) title:@"Copilot CLI を自動検出に戻す" key:@"" toMenu:appMenu];
    self.agentItem = [self addStatus:_initialAgentTitle toMenu:appMenu];
    self.reuseWarningItem = [self addStatus:@"保存先が長いため二重起動時の画面再表示は不可（保護は有効）" toMenu:appMenu];
    self.reuseWarningItem.hidden = YES;
    if (_initialRuntimeTitle != nil) {
        self.runtimeItem = [self addStatus:_initialRuntimeTitle toMenu:appMenu];
    }
    NSString *quit = _candidate ? @"acp-local-ide 配布候補を終了" : @"acp-local-ide プレビューを終了";
    [appMenu addItemWithTitle:quit action:@selector(terminate:) keyEquivalent:@"q"];
    root.submenu = appMenu;
    [menu addItem:root];
    app.mainMenu = menu;
    [app setActivationPolicy:NSApplicationActivationPolicyRegular];

    // A normal tick can itself show a modal dialog. A separate timer must keep
    // draining termination events while AppKit is in a modal run-loop mode.
    _workerTimer = [NSTimer scheduledTimerWithTimeInterval:0.2 target:self selector:@selector(pollWorker:)
                                                userInfo:nil repeats:YES];
    _modalTimer = [NSTimer timerWithTimeInterval:0.2 target:self selector:@selector(pollModalWorker:)
                                       userInfo:nil repeats:YES];
    [NSRunLoop.currentRunLoop addTimer:_modalTimer forMode:NSModalPanelRunLoopMode];
    if (_allowBrowser) {
        ActivateApp(app);
    }
    if (_context != NULL) {
        _callbacks.did_finish_launching(_context);
    }
}

- (void)openBrowser:(id)sender {
    if (_context != NULL) {
        _callbacks.open_browser(_context);
    }
}

- (void)chooseCopilot:(id)sender {
    if (_context != NULL) {
        _callbacks.choose_copilot(_context, 0);
    }
}

- (void)resetCopilot:(id)sender {
    if (_context != NULL) {
        _callbacks.choose_copilot(_context, 1);
    }
}

- (void)pollWorker:(NSTimer *)timer {
    if (_context != NULL) {
        _callbacks.poll(_context, 0);
    }
}

- (void)pollModalWorker:(NSTimer *)timer {
    if (_context != NULL) {
        _callbacks.poll(_context, 1);
    }
}

- (BOOL)applicationShouldHandleReopen:(NSApplication *)app hasVisibleWindows:(BOOL)visible {
    [self openBrowser:app];
    return NO;
}

- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)app {
    return _context != NULL && _callbacks.should_defer_termination(_context)
        ? NSTerminateLater : NSTerminateNow;
}

- (void)applicationWillTerminate:(NSNotification *)notification {
    [self detach];
}

- (void)detach {
    _context = NULL;
    [_workerTimer invalidate];
    [_modalTimer invalidate];
    _workerTimer = nil;
    _modalTimer = nil;
}
@end

void acp_mac_run_launcher(AcpMacLauncherConfig config, AcpMacLauncherCallbacks callbacks, void *context) {
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        AcpMacLauncherDelegate *delegate = [[AcpMacLauncherDelegate alloc] initWithConfig:config
                                                                             callbacks:callbacks context:context];
        app.delegate = delegate;
        [app run];
        [delegate detach];
        app.delegate = nil;
    }
}

static AcpMacLauncherDelegate *CurrentLauncher(void) {
    id<NSApplicationDelegate> delegate = NSApplication.sharedApplication.delegate;
    return [delegate isKindOfClass:AcpMacLauncherDelegate.class] ? (AcpMacLauncherDelegate *)delegate : nil;
}

void acp_mac_set_agent_title(AcpMacString title) {
    @autoreleasepool {
        CurrentLauncher().agentItem.title = StringFromRust(title);
    }
}

void acp_mac_set_runtime_title(AcpMacString title) {
    @autoreleasepool {
        CurrentLauncher().runtimeItem.title = StringFromRust(title);
    }
}

void acp_mac_hide_reuse_warning(uint8_t hidden) {
    CurrentLauncher().reuseWarningItem.hidden = hidden != 0;
}

intptr_t acp_mac_show_alert(AcpMacString title, AcpMacString message, const AcpMacString *buttons, size_t count) {
    @autoreleasepool {
        NSAlert *alert = [[NSAlert alloc] init];
        alert.messageText = StringFromRust(title);
        alert.informativeText = StringFromRust(message);
        for (size_t index = 0; index < count; ++index) {
            NSButton *button = [alert addButtonWithTitle:StringFromRust(buttons[index])];
            if (count > 1 && index + 1 == count) {
                button.keyEquivalent = @"\033";
            }
        }
        ActivateApp(NSApplication.sharedApplication);
        NSModalResponse response = [alert runModal];
        [alert.window orderOut:nil];
        return response;
    }
}

void acp_mac_abort_modal(void) {
    [NSApplication.sharedApplication abortModal];
}

void acp_mac_terminate(void) {
    [NSApplication.sharedApplication terminate:nil];
}

void acp_mac_reply_to_termination(void) {
    [NSApplication.sharedApplication replyToApplicationShouldTerminate:YES];
}
