#import <AppKit/AppKit.h>
#import <WebKit/WebKit.h>
#import <objc/runtime.h>
#include <stdbool.h>

enum {
    MainFrame = 0, ChildFrame = 1, NewFrame = 2,
    Deny = 0, Allow = 1, InWorkspace = 2, InBrowser = 3
};

extern int mm_workspace_route(const void *context, const char *url, int frame, bool userLink);
extern void mm_workspace_drop(void *context);

@interface MMNavigation : NSObject <WKNavigationDelegate>
@property (nonatomic, weak) id<WKNavigationDelegate> original;
@property (nonatomic) void *context;
@end

@implementation MMNavigation
- (void)dealloc {
    if (_context) mm_workspace_drop(_context);
}

- (BOOL)respondsToSelector:(SEL)selector {
    return [super respondsToSelector:selector] || [self.original respondsToSelector:selector];
}

- (id)forwardingTargetForSelector:(SEL)selector {
    if ([self.original respondsToSelector:selector]) return self.original;
    return [super forwardingTargetForSelector:selector];
}

- (void)webView:(WKWebView *)view
    decidePolicyForNavigationAction:(WKNavigationAction *)action
                    decisionHandler:(void (^)(WKNavigationActionPolicy))decision {
    NSURL *url = action.request.URL;
    if (!url) {
        decision(WKNavigationActionPolicyCancel);
        return;
    }
    WKFrameInfo *target = action.targetFrame;
    int frame = target == nil ? NewFrame : target.mainFrame ? MainFrame : ChildFrame;
    BOOL userLink = action.navigationType == WKNavigationTypeLinkActivated && action.sourceFrame.mainFrame;
    int route = mm_workspace_route(self.context, url.absoluteString.UTF8String, frame, userLink);
    if (route == Allow) {
        SEL original = @selector(webView:decidePolicyForNavigationAction:decisionHandler:);
        if ([self.original respondsToSelector:original]) {
            [self.original webView:view decidePolicyForNavigationAction:action decisionHandler:decision];
        } else {
            decision(WKNavigationActionPolicyAllow);
        }
        return;
    }

    decision(WKNavigationActionPolicyCancel);
    if (route == InWorkspace) {
        [view loadRequest:action.request];
    } else if (route == InBrowser) {
        [[NSWorkspace sharedWorkspace] openURL:url];
    } else if (frame == MainFrame) {
        view.window.title = @"Navigation blocked — Workspace > Open in Browser";
    }
}

- (void)webView:(WKWebView *)view
   decidePolicyForNavigationResponse:(WKNavigationResponse *)response
                      decisionHandler:(void (^)(WKNavigationResponsePolicy))decision {
    NSURL *url = response.response.URL;
    if (response.forMainFrame &&
        (!url || mm_workspace_route(self.context, url.absoluteString.UTF8String, MainFrame, false) != Allow)) {
        decision(WKNavigationResponsePolicyCancel);
        view.window.title = @"Navigation blocked — Workspace > Open in Browser";
        return;
    }
    SEL original = @selector(webView:decidePolicyForNavigationResponse:decisionHandler:);
    if ([self.original respondsToSelector:original]) {
        [self.original webView:view decidePolicyForNavigationResponse:response decisionHandler:decision];
    } else {
        decision(WKNavigationResponsePolicyAllow);
    }
}

- (void)webView:(WKWebView *)view didFinishNavigation:(WKNavigation *)navigation {
    view.window.title = @"Mattermost Workspace";
    if ([self.original respondsToSelector:_cmd]) {
        [self.original webView:view didFinishNavigation:navigation];
    }
}

- (void)webView:(WKWebView *)view didFailProvisionalNavigation:(WKNavigation *)navigation withError:(NSError *)error {
    if (error.code != NSURLErrorCancelled) {
        view.window.title = @"Couldn’t load workspace — Workspace > Reload";
    }
    if ([self.original respondsToSelector:_cmd]) {
        [self.original webView:view didFailProvisionalNavigation:navigation withError:error];
    }
}
@end

void mm_workspace_install(void *platform_webview, void *context, const char *address) {
    WKWebView *view = (__bridge WKWebView *)platform_webview;
    MMNavigation *delegate = [MMNavigation new];
    delegate.original = view.navigationDelegate;
    delegate.context = context;
    // WebKit holds its delegate weakly. Give it the lifetime of this webview.
    static char navigationKey;
    objc_setAssociatedObject(view, &navigationKey, delegate, OBJC_ASSOCIATION_RETAIN_NONATOMIC);
    view.navigationDelegate = delegate;
    view.configuration.preferences.javaScriptCanOpenWindowsAutomatically = NO;
    NSURL *url = [NSURL URLWithString:[NSString stringWithUTF8String:address]];
    if (url) [view loadRequest:[NSURLRequest requestWithURL:url]];
}
