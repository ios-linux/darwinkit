#import <Foundation/Foundation.h>

#if __has_include(<CoreLocation/CoreLocation.h>)
#import <CoreLocation/CoreLocation.h>
#define QUALIFICATION_LOCATION_DELEGATE <CLLocationManagerDelegate>
#else
typedef int CLAuthorizationStatus;
enum {
    kCLAuthorizationStatusDenied = 2,
    kCLAuthorizationStatusAuthorizedAlways = 3,
    kCLAuthorizationStatusAuthorizedWhenInUse = 4
};
typedef struct { double latitude; double longitude; } CLLocationCoordinate2D;
@interface CLLocation : NSObject
- (CLLocationCoordinate2D)coordinate;
@end
@interface CLLocationManager : NSObject
- (void)setDelegate:(id)delegate;
- (CLAuthorizationStatus)authorizationStatus;
- (void)startUpdatingLocation;
- (void)stopUpdatingLocation;
@end
#define QUALIFICATION_LOCATION_DELEGATE
#endif

@interface QualificationLocationProbe : NSObject QUALIFICATION_LOCATION_DELEGATE
@property(nonatomic, copy) NSString *documents;
@property(nonatomic, strong) CLLocationManager *manager;
@property(nonatomic, copy) void (^showStatus)(NSString *);
@end

@implementation QualificationLocationProbe
- (void)record:(NSDictionary *)value name:(NSString *)name {
    NSData *data = [NSJSONSerialization dataWithJSONObject:value options:0 error:NULL];
    [data writeToFile:[self.documents stringByAppendingPathComponent:name] atomically:YES];
}

- (void)locationManagerDidChangeAuthorization:(CLLocationManager *)manager {
    CLAuthorizationStatus status = manager.authorizationStatus;
    [self record:@{@"status": @(status)} name:@"qualification-location-authorization.json"];
    if (status == kCLAuthorizationStatusAuthorizedAlways || status == kCLAuthorizationStatusAuthorizedWhenInUse) {
        [manager startUpdatingLocation];
    } else {
        [manager stopUpdatingLocation];
        if (status == kCLAuthorizationStatusDenied) {
            self.showStatus(@"Location denied");
        }
    }
}

- (void)locationManager:(CLLocationManager *)manager didUpdateLocations:(NSArray<CLLocation *> *)locations {
    CLLocation *latest = locations.lastObject;
    if (!latest) {
        return;
    }
    CLLocationCoordinate2D coordinate = latest.coordinate;
    [self record:@{@"latitude": @(coordinate.latitude), @"longitude": @(coordinate.longitude)}
             name:@"qualification-location.json"];
    self.showStatus([NSString stringWithFormat:@"Location %.4f, %.4f", coordinate.latitude, coordinate.longitude]);
}

- (void)locationManager:(CLLocationManager *)manager didFailWithError:(NSError *)error {
    [self record:@{@"domain": error.domain, @"code": @(error.code)} name:@"qualification-location-error.json"];
}
@end

id qualificationStartLocation(NSString *documents, void (^showStatus)(NSString *)) {
    QualificationLocationProbe *probe = [QualificationLocationProbe new];
    probe.documents = documents;
    probe.showStatus = showStatus;
    probe.manager = [CLLocationManager new];
    [probe.manager setDelegate:probe];
    [probe locationManagerDidChangeAuthorization:probe.manager];
    return probe;
}
