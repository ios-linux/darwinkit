#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>
#import <unistd.h>

#ifndef QUALIFICATION_RUNTIME_SDK
#import <MultipeerConnectivity/MultipeerConnectivity.h>
#else
// The runtime-derived SDK allows linking but lacks the complete umbrella-header dependency chain.
typedef NS_ENUM(NSInteger, MCSessionState) { MCSessionStateNotConnected, MCSessionStateConnecting, MCSessionStateConnected };
typedef NS_ENUM(NSInteger, MCEncryptionPreference) { MCEncryptionOptional, MCEncryptionRequired, MCEncryptionNone };
typedef NS_ENUM(NSInteger, MCSessionSendDataMode) { MCSessionSendDataReliable, MCSessionSendDataUnreliable };
@protocol MCSessionDelegate <NSObject> @end
@protocol MCNearbyServiceAdvertiserDelegate <NSObject> @end
@protocol MCNearbyServiceBrowserDelegate <NSObject> @end
@interface MCPeerID : NSObject
@property(nonatomic, readonly) NSString *displayName;
- (instancetype)initWithDisplayName:(NSString *)displayName;
@end
@interface MCSession : NSObject
@property(nonatomic, weak) id<MCSessionDelegate> delegate;
- (instancetype)initWithPeer:(MCPeerID *)peerID securityIdentity:(NSArray *)identity
        encryptionPreference:(MCEncryptionPreference)encryptionPreference;
- (BOOL)sendData:(NSData *)data toPeers:(NSArray<MCPeerID *> *)peers
        withMode:(MCSessionSendDataMode)mode error:(NSError **)error;
@end
@interface MCNearbyServiceAdvertiser : NSObject
@property(nonatomic, weak) id<MCNearbyServiceAdvertiserDelegate> delegate;
- (instancetype)initWithPeer:(MCPeerID *)peerID discoveryInfo:(NSDictionary *)info serviceType:(NSString *)serviceType;
- (void)startAdvertisingPeer;
- (void)stopAdvertisingPeer;
@end
@interface MCNearbyServiceBrowser : NSObject
@property(nonatomic, weak) id<MCNearbyServiceBrowserDelegate> delegate;
- (instancetype)initWithPeer:(MCPeerID *)peerID serviceType:(NSString *)serviceType;
- (void)startBrowsingForPeers;
- (void)stopBrowsingForPeers;
- (void)invitePeer:(MCPeerID *)peerID toSession:(MCSession *)session withContext:(NSData *)context timeout:(NSTimeInterval)timeout;
@end
#endif

static NSString *const Service = @"iosqual-mc";
static NSString *const Request = @"room-request:1";
static NSString *const State = @"room-state:8";
static NSString *const Acknowledgement = @"room-ack:8";
static NSString *const Confirmation = @"room-confirmed:8";

@interface QualificationMultipeer : NSObject <MCSessionDelegate, MCNearbyServiceAdvertiserDelegate, MCNearbyServiceBrowserDelegate>
@property(nonatomic, copy) NSString *documents;
@property(nonatomic, copy) NSString *role;
@property(nonatomic, copy) NSString *room;
@property(nonatomic, copy) void (^showStatus)(NSString *);
@property(nonatomic, strong) MCSession *session;
@property(nonatomic, strong) MCNearbyServiceAdvertiser *advertiser;
@property(nonatomic, strong) MCNearbyServiceBrowser *browser;
@property(nonatomic, strong) NSMutableArray<NSDictionary *> *events;
@property(nonatomic) NSTimeInterval started;
@property(nonatomic) BOOL invited;
@property(nonatomic) BOOL done;
@property(nonatomic) unsigned int received;
@end

@implementation QualificationMultipeer
- (BOOL)isHost { return [self.role isEqualToString:@"host"]; }

- (NSString *)displayNameForRole:(NSString *)role {
    return [NSString stringWithFormat:@"qualification-%@-%@", role, [self.room substringToIndex:8]];
}

- (void)record:(NSString *)event {
    NSTimeInterval elapsed = NSProcessInfo.processInfo.systemUptime - self.started;
    [self.events addObject:@{@"event": event, @"seconds": @(elapsed)}];
    NSString *path = [self.documents stringByAppendingPathComponent:@"multipeer-result.json"];
    NSDictionary *record = @{@"role": self.role, @"pid": @(getpid()), @"terminal": @(self.done), @"events": self.events};
    NSData *encoded = [NSJSONSerialization dataWithJSONObject:record options:NSJSONWritingPrettyPrinted error:NULL];
    if (![encoded writeToFile:path atomically:YES]) NSLog(@"Multipeer evidence write failed");
    self.showStatus([@"Multipeer " stringByAppendingString:event]);
}

- (void)finish:(NSString *)event {
    if (self.done) return;
    self.done = YES;
    [self record:event];
    [self.advertiser stopAdvertisingPeer];
    [self.browser stopBrowsingForPeers];
}

- (void)startDiscovery {
    MCPeerID *identity = [[MCPeerID alloc] initWithDisplayName:[self displayNameForRole:self.role]];
    self.session = [[MCSession alloc] initWithPeer:identity securityIdentity:nil encryptionPreference:MCEncryptionRequired];
    self.session.delegate = self;
    if ([self isHost]) {
        self.advertiser = [[MCNearbyServiceAdvertiser alloc] initWithPeer:identity discoveryInfo:@{@"run": self.room} serviceType:Service];
        self.advertiser.delegate = self;
        [self record:@"advertising-requested"];
        [self.advertiser startAdvertisingPeer];
    } else {
        self.browser = [[MCNearbyServiceBrowser alloc] initWithPeer:identity serviceType:Service];
        self.browser.delegate = self;
        [self record:@"browse-requested"];
        [self.browser startBrowsingForPeers];
    }
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 90 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
        [self finish:@"timed-out"];
    });
}

- (void)waitForStartFile:(NSString *)path {
    NSString *value = [NSString stringWithContentsOfFile:path encoding:NSUTF8StringEncoding error:NULL];
    if ([value isEqualToString:self.room]) {
        [self startDiscovery];
    } else if (NSProcessInfo.processInfo.systemUptime - self.started >= 720) {
        [self finish:@"start-file-timeout"];
    } else {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC / 4), dispatch_get_main_queue(), ^{
            [self waitForStartFile:path];
        });
    }
}

- (void)startWhenBothGuestsReady:(BOOL)wait {
    self.events = [NSMutableArray new];
    self.started = NSProcessInfo.processInfo.systemUptime;
    if (wait) {
        [self record:@"ready-for-discovery"];
        [self waitForStartFile:[self.documents stringByAppendingPathComponent:@"multipeer-start.txt"]];
    } else {
        [self startDiscovery];
    }
}

- (void)browser:(MCNearbyServiceBrowser *)browser foundPeer:(MCPeerID *)peer
        withDiscoveryInfo:(NSDictionary<NSString *, NSString *> *)info {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (self.done || self.invited || ![info[@"run"] isEqualToString:self.room] ||
            ![peer.displayName isEqualToString:[self displayNameForRole:@"host"]]) return;
        self.invited = YES;
        [self record:@"host-discovered"];
        [browser invitePeer:peer toSession:self.session withContext:[self.room dataUsingEncoding:NSUTF8StringEncoding] timeout:30];
        [self record:@"invited-host"];
    });
}

- (void)browser:(MCNearbyServiceBrowser *)browser lostPeer:(MCPeerID *)peer {}

- (void)browser:(MCNearbyServiceBrowser *)browser didNotStartBrowsingForPeers:(NSError *)error {
    dispatch_async(dispatch_get_main_queue(), ^{
        [self finish:[NSString stringWithFormat:@"browse-error:%@:%ld", error.domain, (long)error.code]];
    });
}

- (void)advertiser:(MCNearbyServiceAdvertiser *)advertiser didNotStartAdvertisingPeer:(NSError *)error {
    dispatch_async(dispatch_get_main_queue(), ^{
        [self finish:[NSString stringWithFormat:@"advertise-error:%@:%ld", error.domain, (long)error.code]];
    });
}

- (void)advertiser:(MCNearbyServiceAdvertiser *)advertiser didReceiveInvitationFromPeer:(MCPeerID *)peer
        withContext:(NSData *)context invitationHandler:(void (^)(BOOL, MCSession *))reply {
    dispatch_async(dispatch_get_main_queue(), ^{
        NSData *expected = [self.room dataUsingEncoding:NSUTF8StringEncoding];
        BOOL accept = !self.done && !self.invited && [context isEqualToData:expected] &&
            [peer.displayName isEqualToString:[self displayNameForRole:@"join"]];
        if (accept) {
            self.invited = YES;
            [self record:@"invitation-accepted"];
        }
        reply(accept, accept ? self.session : nil);
    });
}

- (BOOL)send:(NSString *)message to:(MCPeerID *)peer {
    NSError *error = nil;
    if (![self.session sendData:[message dataUsingEncoding:NSUTF8StringEncoding] toPeers:@[peer]
                        withMode:MCSessionSendDataReliable error:&error]) {
        [self finish:[NSString stringWithFormat:@"send-error:%@:%ld", error.domain, (long)error.code]];
        return NO;
    }
    [self record:[@"sent:" stringByAppendingString:message]];
    return YES;
}

- (void)session:(MCSession *)session peer:(MCPeerID *)peer didChangeState:(MCSessionState)state {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (self.done) return;
        if (state == MCSessionStateConnected) {
            [self record:@"connected"];
            if (![self isHost]) [self send:Request to:peer];
        } else if (state == MCSessionStateConnecting) {
            [self record:@"connecting"];
        } else if (self.invited) {
            [self record:@"disconnected"];
        }
    });
}

- (void)session:(MCSession *)session didReceiveData:(NSData *)data fromPeer:(MCPeerID *)peer {
    dispatch_async(dispatch_get_main_queue(), ^{
        if (self.done) return;
        BOOL host = [self isHost];
        NSString *expected = self.received == 0 ? (host ? Request : State) : (host ? Acknowledgement : Confirmation);
        if (![data isEqualToData:[expected dataUsingEncoding:NSUTF8StringEncoding]]) {
            [self finish:@"incorrect-payload"];
            return;
        }
        [self record:[@"received:" stringByAppendingString:expected]];
        self.received += 1;
        if (self.received == 1) {
            [self send:(host ? State : Acknowledgement) to:peer];
        } else if (!host || [self send:Confirmation to:peer]) {
            [self finish:@"passed"];
        }
    });
}

- (void)session:(MCSession *)session didReceiveStream:(NSInputStream *)stream withName:(NSString *)name fromPeer:(MCPeerID *)peer {}
- (void)session:(MCSession *)session didStartReceivingResourceWithName:(NSString *)name fromPeer:(MCPeerID *)peer withProgress:(NSProgress *)progress {}
- (void)session:(MCSession *)session didFinishReceivingResourceWithName:(NSString *)name fromPeer:(MCPeerID *)peer atURL:(NSURL *)url withError:(NSError *)error {}
@end

id qualificationStartMultipeer(NSString *documents, void (^showStatus)(NSString *)) {
    NSDictionary *environment = NSProcessInfo.processInfo.environment;
    NSString *role = environment[@"QUALIFICATION_MULTIPEER_ROLE"];
    NSString *room = environment[@"QUALIFICATION_MULTIPEER_ROOM"];
    if (!([role isEqualToString:@"host"] || [role isEqualToString:@"join"]) || room.length != 32) return nil;
    QualificationMultipeer *probe = [QualificationMultipeer new];
    probe.documents = documents;
    probe.role = role;
    probe.room = room;
    probe.showStatus = showStatus;
    [probe startWhenBothGuestsReady:[environment[@"QUALIFICATION_MULTIPEER_WAIT_FOR_START"] isEqualToString:@"1"]];
    return probe;
}
