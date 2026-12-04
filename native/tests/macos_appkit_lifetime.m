// Compile this standalone test with ARC and blocks, linking AppKit, Foundation
// and CoreGraphics. It does not start NSApplication, a panel, or Chrome.
#import "../macos_appkit.m"
#include <assert.h>
#include <string.h>

typedef struct {
    unsigned completions;
    unsigned releases;
    unsigned normal_ticks;
    unsigned modal_ticks;
    unsigned open_requests;
    unsigned selections;
    unsigned resets;
    BOOL defer_termination;
} Calls;

static void CompleteChrome(void *context, uint8_t success) {
    assert(success == 1);
    ++((Calls *)context)->completions;
}

static void ReleaseChrome(void *context) {
    ++((Calls *)context)->releases;
}

static void (^HoldChromeCallback(Calls *calls))(void) {
    AcpChromeRequest *request = [[AcpChromeRequest alloc] initWithContext:calls completion:CompleteChrome
                                                             releaseContext:ReleaseChrome];
    return [^{ [request finish:YES]; } copy];
}

static void TestChromeCompletion(void) {
    Calls delayed = {0};
    @autoreleasepool {
        void (^callback)(void) = HoldChromeCallback(&delayed);
        // The ARC holder is still alive after the callee's scope has ended.
        assert(delayed.releases == 0);
        callback();
        callback();
        assert(delayed.completions == 1);
    }
    assert(delayed.releases == 1);

    Calls discarded = {0};
    @autoreleasepool {
        void (^callback)(void) = HoldChromeCallback(&discarded);
        assert(callback != nil && discarded.releases == 0);
    }
    assert(discarded.completions == 0 && discarded.releases == 1);
}

static void OpenBrowser(void *context) {
    ++((Calls *)context)->open_requests;
}

static void ChooseCopilot(void *context, uint8_t reset) {
    Calls *calls = context;
    if (reset) {
        ++calls->resets;
    } else {
        ++calls->selections;
    }
}

static uint8_t DeferTermination(void *context) {
    return ((Calls *)context)->defer_termination;
}

static void Poll(void *context, uint8_t modal) {
    Calls *calls = context;
    if (modal) {
        ++calls->modal_ticks;
    } else {
        ++calls->normal_ticks;
    }
}

static void TestDelegateDetachment(void) {
    Calls calls = {.defer_termination = YES};
    // The delegate only forwards or ignores the sender in these callbacks.
    NSApplication *sender = (NSApplication *)[[NSObject alloc] init];
    AcpMacLauncherCallbacks callbacks = {
        .open_browser = OpenBrowser,
        .choose_copilot = ChooseCopilot,
        .should_defer_termination = DeferTermination,
        .poll = Poll,
    };
    AcpMacLauncherDelegate *delegate = [[AcpMacLauncherDelegate alloc] initWithConfig:(AcpMacLauncherConfig){0}
                                                                             callbacks:callbacks context:&calls];
    [delegate pollWorker:nil];
    [delegate pollModalWorker:nil];
    assert([delegate applicationShouldHandleReopen:sender hasVisibleWindows:NO] == NO);
    [delegate chooseCopilot:nil];
    [delegate resetCopilot:nil];
    assert([delegate applicationShouldTerminate:sender] == NSTerminateLater);
    calls.defer_termination = NO;
    assert([delegate applicationShouldTerminate:sender] == NSTerminateNow);
    calls.defer_termination = YES;

    [delegate applicationWillTerminate:[NSNotification notificationWithName:NSApplicationWillTerminateNotification object:sender]];
    [delegate detach];
    [delegate pollWorker:nil];
    [delegate pollModalWorker:nil];
    [delegate openBrowser:nil];
    [delegate chooseCopilot:nil];
    [delegate resetCopilot:nil];
    assert([delegate applicationShouldTerminate:sender] == NSTerminateNow);
    assert(calls.normal_ticks == 1 && calls.modal_ticks == 1);
    assert(calls.open_requests == 1 && calls.selections == 1 && calls.resets == 1);
}

static void ReceivePickerPath(void *context, AcpMacString path) {
    const char *expected = "/tmp/合成 選択";
    assert(path.length == strlen(expected));
    assert(memcmp(path.data, expected, path.length) == 0);
    ++*(unsigned *)context;
}

static void TestPickerResponses(void) {
    unsigned paths = 0;
    assert(PickerResult(NSModalResponseOK, @"/tmp/合成 選択", &paths, ReceivePickerPath) == 1);
    assert(PickerResult(NSModalResponseCancel, nil, &paths, ReceivePickerPath) == 0);
    assert(PickerResult(NSModalResponseAbort, nil, &paths, ReceivePickerPath) == -1);
    assert(PickerResult(NSModalResponseStop, nil, &paths, ReceivePickerPath) == -1);
    assert(PickerResult(NSModalResponseOK, nil, &paths, ReceivePickerPath) == -1);
    assert(paths == 1);
}

int main(void) {
    @autoreleasepool {
        TestChromeCompletion();
        TestDelegateDetachment();
        TestPickerResponses();
    }
}
