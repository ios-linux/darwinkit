#import <Foundation/Foundation.h>

@interface QualificationBackgroundProbe : NSObject
- (instancetype)initWithDocuments:(NSString *)documents showStatus:(void (^)(NSString *))showStatus;
- (void)didBecomeActive;
- (void)didEnterBackground;
@end
