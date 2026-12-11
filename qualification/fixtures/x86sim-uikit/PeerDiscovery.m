#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>

static NSString *const serviceType = @"_iosqual._tcp.";

@interface QualificationDiscovery : NSObject <NSNetServiceDelegate, NSNetServiceBrowserDelegate>
@property(nonatomic, copy) NSString *documents;
@property(nonatomic, copy) NSString *serviceName;
@property(nonatomic, strong) NSNetService *publisher;
@property(nonatomic, strong) NSNetServiceBrowser *browser;
@property(nonatomic, strong) NSNetService *discoveredService;
@property(nonatomic) BOOL done;
@end

@implementation QualificationDiscovery
- (void)writeResult:(NSString *)result file:(NSString *)file {
    [[result stringByAppendingString:@"\n"] writeToFile:[self.documents stringByAppendingPathComponent:file]
        atomically:YES encoding:NSUTF8StringEncoding error:NULL];
}

- (void)finish:(NSString *)result {
    if (self.done) return;
    self.done = YES;
    [self.browser stop];
    [self.discoveredService stop];
    [self writeResult:result file:@"bonjour-result.txt"];
}

- (void)browse {
    self.browser = [NSNetServiceBrowser new];
    self.browser.delegate = self;
    [self.browser searchForServicesOfType:serviceType inDomain:@"local."];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 25 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [self finish:self.discoveredService ? @"resolve timed out" : @"browse timed out without finding the service"];
    });
}

- (void)startAsHost:(BOOL)host {
    if (!host) {
        [self browse];
        return;
    }
    self.publisher = [[NSNetService alloc] initWithDomain:@"local." type:serviceType name:self.serviceName port:0];
    self.publisher.delegate = self;
    [self.publisher publishWithOptions:NSNetServiceListenForConnections | NSNetServiceNoAutoRename];
}

- (void)netServiceDidPublish:(NSNetService *)sender {
    [self writeResult:[NSString stringWithFormat:@"published port=%ld", (long)sender.port] file:@"bonjour-ready.txt"];
    [self browse];
}

- (void)netService:(NSNetService *)sender didNotPublish:(NSDictionary<NSString *, NSNumber *> *)error {
    [self finish:[NSString stringWithFormat:@"publish failed code=%@", error[NSNetServicesErrorCode]]];
}

- (void)netServiceBrowser:(NSNetServiceBrowser *)browser didNotSearch:(NSDictionary<NSString *, NSNumber *> *)error {
    [self finish:[NSString stringWithFormat:@"browse failed code=%@", error[NSNetServicesErrorCode]]];
}

- (void)netServiceBrowser:(NSNetServiceBrowser *)browser didFindService:(NSNetService *)service moreComing:(BOOL)moreComing {
    if (self.done || self.discoveredService || ![service.name isEqualToString:self.serviceName]) return;
    self.discoveredService = service;
    service.delegate = self;
    [service resolveWithTimeout:15];
}

- (void)netServiceDidResolveAddress:(NSNetService *)sender {
    if (sender.port > 0 && sender.hostName.length > 0) {
        [self finish:[NSString stringWithFormat:@"resolved port=%ld", (long)sender.port]];
    } else {
        [self finish:@"resolve returned an incomplete endpoint"];
    }
}

- (void)netService:(NSNetService *)sender didNotResolve:(NSDictionary<NSString *, NSNumber *> *)error {
    [self finish:[NSString stringWithFormat:@"resolve failed code=%@", error[NSNetServicesErrorCode]]];
}
@end

void qualificationStartPeerDiscovery(NSString *documents) {
    static QualificationDiscovery *discovery;
    NSDictionary<NSString *, NSString *> *environment = NSProcessInfo.processInfo.environment;
    NSString *role = environment[@"QUALIFICATION_BONJOUR_ROLE"];
    NSString *name = environment[@"QUALIFICATION_BONJOUR_NAME"];
    if (!([role isEqualToString:@"host"] || [role isEqualToString:@"join"]) || name.length == 0) return;
    discovery = [QualificationDiscovery new];
    discovery.documents = documents;
    discovery.serviceName = name;
    [discovery startAsHost:[role isEqualToString:@"host"]];
}
