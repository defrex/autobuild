#import <Cocoa/Cocoa.h>
#include <ghostty.h>

static ghostty_app_t terminal;

@interface TerminalView : NSView <NSWindowDelegate>
@property(nonatomic, readonly) ghostty_surface_t surface;
- (BOOL)start:(NSURL *)folder;
- (void)stop;
@end

static TerminalView *viewFor(void *data) {
    return (__bridge TerminalView *)data;
}

static void wakeup(void *data) {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (terminal) ghostty_app_tick(terminal);
    });
}

static void closeSurface(void *data, bool running) {
    // Defer destruction until Ghostty has returned from its callback.
    TerminalView *view = viewFor(data);
    dispatch_async(dispatch_get_main_queue(), ^{
        if (view.surface) [view.window close];
    });
}

static bool action(ghostty_app_t app, ghostty_target_s target, ghostty_action_s event) {
    if (target.tag != GHOSTTY_TARGET_SURFACE) return false;
    ghostty_surface_t surface = target.target.surface;
    switch (event.tag) {
        case GHOSTTY_ACTION_RENDER:
            ghostty_surface_draw(surface);
            return true;
        case GHOSTTY_ACTION_SHOW_CHILD_EXITED:
            // Keep failures visible with Ghostty's diagnostic and close-on-key prompt.
            if (event.action.child_exited.exit_code != 0) return false;
            closeSurface(ghostty_surface_userdata(surface), false);
            return true;
        default:
            return false;
    }
}

// AppKit handles explicit paste. Autobuild already writes selections via pbcopy.
// Don't grant clipboard access to escape sequences in repository output.
static ghostty_clipboard_read_result_e readClipboard(void *data, ghostty_clipboard_e kind,
        void *request, const char *const *types, size_t count, bool list) {
    return GHOSTTY_CLIPBOARD_READ_UNSUPPORTED;
}

static void confirmClipboard(void *data, const ghostty_clipboard_confirm_s *contents,
        void *request, ghostty_clipboard_request_e kind) {
    ghostty_surface_deny_clipboard_request(viewFor(data).surface, request);
}

static void writeClipboard(void *data, ghostty_clipboard_e kind,
        const ghostty_clipboard_content_s *contents, size_t count, bool confirm) {}

static ghostty_input_mods_e modifiers(NSEvent *event) {
    NSEventModifierFlags flags = event.modifierFlags;
    return (flags & NSEventModifierFlagShift ? GHOSTTY_MODS_SHIFT : 0)
         | (flags & NSEventModifierFlagControl ? GHOSTTY_MODS_CTRL : 0)
         | (flags & NSEventModifierFlagOption ? GHOSTTY_MODS_ALT : 0)
         | (flags & NSEventModifierFlagCommand ? GHOSTTY_MODS_SUPER : 0)
         | (flags & NSEventModifierFlagCapsLock ? GHOSTTY_MODS_CAPS : 0);
}

@implementation TerminalView
- (BOOL)start:(NSURL *)folder {
    NSString *binDir = NSBundle.mainBundle.executablePath.stringByDeletingLastPathComponent;
    NSString *binary = [binDir stringByAppendingPathComponent:@"ab"];
    NSString *script = [NSBundle.mainBundle pathForResource:@"launch" ofType:@"sh"];
    if (!script || ![NSFileManager.defaultManager isExecutableFileAtPath:binary]) return NO;

    ghostty_env_var_s env[] = {
        {"AUTOBUILD_BINARY", binary.fileSystemRepresentation},
        {"AUTOBUILD_FOLDER", folder.fileSystemRepresentation},
        {"AUTOBUILD_LAUNCHER", script.fileSystemRepresentation},
    };
    ghostty_surface_config_s config = ghostty_surface_config_new();
    config.platform_tag = GHOSTTY_PLATFORM_MACOS;
    config.platform.macos.nsview = (__bridge void *)self;
    config.userdata = (__bridge void *)self;
    config.scale_factor = self.window.backingScaleFactor;
    config.working_directory = folder.fileSystemRepresentation;
    config.env_vars = env;
    config.env_var_count = sizeof(env) / sizeof(*env);
    config.command = "/bin/bash --noprofile --norc \"$AUTOBUILD_LAUNCHER\"";
    _surface = ghostty_surface_new(terminal, &config);
    [self updateSize];
    return _surface != NULL;
}

- (void)stop {
    if (!_surface) return;
    ghostty_surface_t old = _surface;
    _surface = NULL;
    ghostty_surface_free(old);
}

- (BOOL)acceptsFirstResponder { return YES; }
- (BOOL)isFlipped { return YES; }
- (void)windowDidBecomeKey:(NSNotification *)note {
    if (_surface) ghostty_surface_set_focus(_surface, true);
}
- (void)windowDidResignKey:(NSNotification *)note {
    if (_surface) ghostty_surface_set_focus(_surface, false);
}

- (void)updateSize {
    if (!_surface) return;
    CGFloat scale = self.window.backingScaleFactor;
    NSSize pixels = [self convertSizeToBacking:self.bounds.size];
    ghostty_surface_set_content_scale(_surface, scale, scale);
    ghostty_surface_set_size(_surface, pixels.width, pixels.height);
    NSNumber *screen = self.window.screen.deviceDescription[@"NSScreenNumber"];
    if (screen) ghostty_surface_set_display_id(_surface, screen.unsignedIntValue);
    ghostty_surface_refresh(_surface);
}
- (void)setFrameSize:(NSSize)size {
    [super setFrameSize:size];
    [self updateSize];
}
- (void)viewDidChangeBackingProperties { [self updateSize]; }
- (void)windowDidChangeScreen:(NSNotification *)note { [self updateSize]; }

- (void)sendKey:(NSEvent *)event action:(ghostty_input_action_e)action {
    if (!_surface) return;
    NSString *base = [event charactersByApplyingModifiers:0];
    NSString *text = event.characters;
    unichar first = text.length ? [text characterAtIndex:0] : 0;
    BOOL printable = first >= 32 && first != 127 && !(first >= 0xf700 && first <= 0xf8ff);
    ghostty_input_key_s key = {
        .action = action,
        .keycode = event.keyCode,
        .mods = modifiers(event),
        .consumed_mods = modifiers(event) & (GHOSTTY_MODS_SHIFT | GHOSTTY_MODS_ALT),
        .unshifted_codepoint = base.length ? [base characterAtIndex:0] : 0,
        .text = printable && action != GHOSTTY_ACTION_RELEASE ? text.UTF8String : NULL,
    };
    ghostty_surface_key(_surface, key);
}
- (void)keyDown:(NSEvent *)event {
    [self sendKey:event action:event.isARepeat ? GHOSTTY_ACTION_REPEAT : GHOSTTY_ACTION_PRESS];
}
- (void)keyUp:(NSEvent *)event { [self sendKey:event action:GHOSTTY_ACTION_RELEASE]; }

- (void)paste:(id)sender {
    if (!_surface) return;
    NSString *text = [NSPasteboard.generalPasteboard stringForType:NSPasteboardTypeString];
    if (text.length) {
        ghostty_surface_text(_surface, text.UTF8String, [text lengthOfBytesUsingEncoding:NSUTF8StringEncoding]);
    } else {
        // Ctrl-V invokes the TUI's native image reader.
        ghostty_input_key_s key = {.action = GHOSTTY_ACTION_PRESS, .keycode = 9,
                                   .mods = GHOSTTY_MODS_CTRL, .unshifted_codepoint = 'v'};
        ghostty_surface_key(_surface, key);
        key.action = GHOSTTY_ACTION_RELEASE;
        ghostty_surface_key(_surface, key);
    }
}
- (void)copy:(id)sender {
    ghostty_text_s text;
    if (!_surface || !ghostty_surface_read_selection(_surface, &text)) return;
    NSString *value = [[NSString alloc] initWithBytes:text.text length:text.text_len
                                             encoding:NSUTF8StringEncoding];
    ghostty_surface_free_text(_surface, &text);
    if (value) {
        [NSPasteboard.generalPasteboard clearContents];
        [NSPasteboard.generalPasteboard setString:value forType:NSPasteboardTypeString];
    }
}

- (void)mouseMoved:(NSEvent *)event {
    if (!_surface) return;
    NSPoint point = [self convertPoint:event.locationInWindow fromView:nil];
    ghostty_surface_mouse_pos(_surface, point.x, point.y, modifiers(event));
}
- (void)mouseDragged:(NSEvent *)event { [self mouseMoved:event]; }
- (void)mouseDown:(NSEvent *)event {
    [self mouseMoved:event];
    if (_surface) ghostty_surface_mouse_button(_surface, GHOSTTY_MOUSE_PRESS, GHOSTTY_MOUSE_LEFT, modifiers(event));
}
- (void)mouseUp:(NSEvent *)event {
    [self mouseMoved:event];
    if (_surface) ghostty_surface_mouse_button(_surface, GHOSTTY_MOUSE_RELEASE, GHOSTTY_MOUSE_LEFT, modifiers(event));
}
- (void)scrollWheel:(NSEvent *)event {
    [self mouseMoved:event];
    if (_surface) ghostty_surface_mouse_scroll(_surface, event.scrollingDeltaX,
        event.scrollingDeltaY, event.hasPreciseScrollingDeltas ? 1 : 0);
}
@end

@interface Launcher : NSObject <NSApplicationDelegate>
@end

@implementation Launcher {
    NSMutableSet<NSWindow *> *_windows;
}

- (void)windowClosing:(NSNotification *)note {
    NSWindow *window = note.object;
    if (![_windows containsObject:window]) return;
    [(TerminalView *)window.contentView stop];
    [_windows removeObject:window];
    if (!_windows.count) [NSApp terminate:nil];
}
- (void)applicationDidBecomeActive:(NSNotification *)note {
    if (terminal) ghostty_app_set_focus(terminal, true);
}
- (void)applicationDidResignActive:(NSNotification *)note {
    if (terminal) ghostty_app_set_focus(terminal, false);
}
- (void)applicationWillTerminate:(NSNotification *)note {
    for (NSWindow *window in _windows) {
        [(TerminalView *)window.contentView stop];
    }
    ghostty_app_free(terminal);
    terminal = NULL;
}

- (void)openFolder:(id)sender {
    NSOpenPanel *panel = NSOpenPanel.openPanel;
    panel.canChooseFiles = NO;
    panel.canChooseDirectories = YES;
    panel.prompt = @"Open in Autobuild";
    panel.message = @"Choose a repository to open in Autobuild.";
    if ([panel runModal] != NSModalResponseOK) {
        if (!_windows.count) [NSApp terminate:nil];
        return;
    }

    NSURL *folder = panel.URL;
    NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 1100, 720)
        styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable |
                  NSWindowStyleMaskResizable | NSWindowStyleMaskMiniaturizable
        backing:NSBackingStoreBuffered defer:NO];
    window.releasedWhenClosed = NO;
    [_windows addObject:window];
    window.title = [@"Autobuild — " stringByAppendingString:folder.lastPathComponent];
    window.representedURL = folder;
    window.acceptsMouseMovedEvents = YES;
    window.contentMinSize = NSMakeSize(480, 300);
    [window center];
    TerminalView *view = [[TerminalView alloc] initWithFrame:window.contentView.bounds];
    window.contentView = view;
    window.delegate = view;
    if (![view start:folder]) {
        NSAlert *alert = [NSAlert new];
        alert.messageText = @"Couldn’t start the Autobuild terminal.";
        alert.informativeText = folder.path;
        [alert runModal];
        [window close];
        return;
    }
    [window makeFirstResponder:view];
    [window makeKeyAndOrderFront:nil];
}

- (void)applicationDidFinishLaunching:(NSNotification *)note {
    _windows = [NSMutableSet new];
    [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(windowClosing:)
        name:NSWindowWillCloseNotification object:nil];
    NSApp.mainMenu = [NSMenu new];
    for (NSString *name in @[@"Autobuild", @"File", @"Edit", @"Window"]) {
        NSMenu *menu = [[NSMenu alloc] initWithTitle:name];
        [NSApp.mainMenu addItemWithTitle:name action:nil keyEquivalent:@""].submenu = menu;
        if ([name isEqual:@"Autobuild"]) {
            [menu addItemWithTitle:@"Quit Autobuild" action:@selector(terminate:) keyEquivalent:@"q"];
        } else if ([name isEqual:@"File"]) {
            [menu addItemWithTitle:@"Open Folder…" action:@selector(openFolder:) keyEquivalent:@"o"].target = self;
            [menu addItemWithTitle:@"Close Window" action:@selector(performClose:) keyEquivalent:@"w"];
        } else if ([name isEqual:@"Edit"]) {
            [menu addItemWithTitle:@"Copy" action:@selector(copy:) keyEquivalent:@"c"];
            [menu addItemWithTitle:@"Paste" action:@selector(paste:) keyEquivalent:@"v"];
        } else {
            [menu addItemWithTitle:@"Minimize" action:@selector(performMiniaturize:) keyEquivalent:@"m"];
            NSApp.windowsMenu = menu;
        }
    }
    if (@available(macOS 14.0, *)) [NSApp activate];
    else [NSApp activateIgnoringOtherApps:YES];
    [self openFolder:nil];
}
@end

int main(int argc, char **argv) {
    @autoreleasepool {
        [NSApplication sharedApplication];
        [NSApp setActivationPolicy:NSApplicationActivationPolicyRegular];
        if (ghostty_init(argc, argv) != GHOSTTY_SUCCESS) return 1;
        ghostty_runtime_config_s runtime = {
            .wakeup_cb = wakeup,
            .action_cb = action,
            .read_clipboard_cb = readClipboard,
            .confirm_read_clipboard_cb = confirmClipboard,
            .write_clipboard_cb = writeClipboard,
            .close_surface_cb = closeSurface,
        };
        ghostty_config_t config = ghostty_config_new();
        if (!config) return 1;
        ghostty_config_finalize(config);
        terminal = ghostty_app_new(&runtime, config);
        ghostty_config_free(config);
        if (!terminal) return 1;

        __attribute__((objc_precise_lifetime)) Launcher *launcher = [Launcher new];
        NSApp.delegate = launcher;
        [NSApp run];
    }
    return 0;
}
