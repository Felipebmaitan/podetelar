// MIT. AVFoundation camera discovery, permission and video-only capture.
#import <AVFoundation/AVFoundation.h>
#include <math.h>

typedef void (*PermissionCallback)(void *, bool);
typedef void (*FrameCallback)(void *, const uint8_t *, size_t);

void podetelar_camera_permission(void *context, PermissionCallback callback) {
    @autoreleasepool {
        AVAuthorizationStatus status = [AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo];
        if (status == AVAuthorizationStatusNotDetermined &&
            [NSBundle.mainBundle objectForInfoDictionaryKey:@"NSCameraUsageDescription"] != nil) {
            [AVCaptureDevice requestAccessForMediaType:AVMediaTypeVideo completionHandler:^(BOOL granted) {
                callback(context, granted);
            }];
        } else {
            callback(context, status == AVAuthorizationStatusAuthorized);
        }
    }
}

char *podetelar_camera_devices(void) {
    @autoreleasepool {
        AVCaptureDeviceDiscoverySession *discovery = [AVCaptureDeviceDiscoverySession
            discoverySessionWithDeviceTypes:@[AVCaptureDeviceTypeBuiltInWideAngleCamera,
                                              AVCaptureDeviceTypeExternal,
                                              AVCaptureDeviceTypeContinuityCamera]
            mediaType:AVMediaTypeVideo position:AVCaptureDevicePositionUnspecified];
        NSString *defaultID = [AVCaptureDevice defaultDeviceWithMediaType:AVMediaTypeVideo].uniqueID;
        NSMutableArray *devices = [NSMutableArray array];
        for (AVCaptureDevice *device in discovery.devices) {
            NSMutableArray *formats = [NSMutableArray array];
            for (AVCaptureDeviceFormat *format in device.formats) {
                CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(format.formatDescription);
                for (AVFrameRateRange *range in format.videoSupportedFrameRateRanges) {
                    [formats addObject:@{@"width": @(size.width), @"height": @(size.height),
                                         @"minFps": @(range.minFrameRate), @"maxFps": @(range.maxFrameRate)}];
                }
            }
            [devices addObject:@{@"id": device.uniqueID, @"name": device.localizedName,
                                 @"preferred": @([device.uniqueID isEqualToString:defaultID]),
                                 @"formats": formats}];
        }
        NSData *json = [NSJSONSerialization dataWithJSONObject:devices options:0 error:NULL];
        NSString *text = [[NSString alloc] initWithData:json encoding:NSUTF8StringEncoding];
        return text ? strdup(text.UTF8String) : NULL;
    }
}

@interface PodeTelarCamera : NSObject <AVCaptureVideoDataOutputSampleBufferDelegate>
@property(nonatomic, strong) AVCaptureSession *session;
@property(nonatomic, strong) AVCaptureVideoDataOutput *output;
@property(nonatomic, strong) dispatch_queue_t frames;
@property(nonatomic) void *context;
@property(nonatomic) FrameCallback callback;
@property(nonatomic) size_t width;
@property(nonatomic) size_t height;
@end

@implementation PodeTelarCamera
- (void)captureOutput:(AVCaptureOutput *)output
    didOutputSampleBuffer:(CMSampleBufferRef)sample
           fromConnection:(AVCaptureConnection *)connection {
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image || CVPixelBufferGetWidth(image) != self.width ||
        CVPixelBufferGetHeight(image) != self.height ||
        CVPixelBufferGetPixelFormatType(image) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferLockBaseAddress(image, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) {
        return;
    }
    const uint8_t *bytes = CVPixelBufferGetBaseAddress(image);
    if (bytes) {
        self.callback(self.context, bytes, CVPixelBufferGetBytesPerRow(image));
    }
    CVPixelBufferUnlockBaseAddress(image, kCVPixelBufferLock_ReadOnly);
}
@end

void *podetelar_camera_start(const char *identifier, uint32_t width, uint32_t height, double fps,
                            void *context, FrameCallback callback) {
    @autoreleasepool {
        if ([AVCaptureDevice authorizationStatusForMediaType:AVMediaTypeVideo] != AVAuthorizationStatusAuthorized) {
            return NULL;
        }
        AVCaptureDevice *device = [AVCaptureDevice deviceWithUniqueID:@(identifier)];
        if (![device hasMediaType:AVMediaTypeVideo] || !device.connected) {
            return NULL;
        }
        AVCaptureDeviceFormat *selected = nil;
        CMTime duration = kCMTimeInvalid;
        for (AVCaptureDeviceFormat *format in device.formats) {
            CMVideoDimensions size = CMVideoFormatDescriptionGetDimensions(format.formatDescription);
            if (size.width != (int32_t)width || size.height != (int32_t)height) {
                continue;
            }
            for (AVFrameRateRange *range in format.videoSupportedFrameRateRanges) {
                if (fps < range.minFrameRate || fps > range.maxFrameRate) {
                    continue;
                }
                selected = format;
                duration = CMTimeMakeWithSeconds(1 / fps, 1000000000);
                duration = CMTimeMaximum(range.minFrameDuration, CMTimeMinimum(range.maxFrameDuration, duration));
                break;
            }
            if (selected) {
                break;
            }
        }
        if (!selected) {
            return NULL;
        }
        AVCaptureDeviceInput *input = [AVCaptureDeviceInput deviceInputWithDevice:device error:NULL];
        AVCaptureVideoDataOutput *output = [[AVCaptureVideoDataOutput alloc] init];
        output.videoSettings = @{(id)kCVPixelBufferPixelFormatTypeKey: @(kCVPixelFormatType_32BGRA)};
        output.alwaysDiscardsLateVideoFrames = YES;
        AVCaptureSession *session = [[AVCaptureSession alloc] init];
        if (!input || ![session canAddInput:input] || ![session canAddOutput:output]) {
            return NULL;
        }
        [session beginConfiguration];
        [session addInput:input];
        [session addOutput:output];
        [session commitConfiguration];

        // Local display mirrors the camera in Rust. Keep published frames unmirrored.
        AVCaptureConnection *connection = [output connectionWithMediaType:AVMediaTypeVideo];
        if (connection.supportsVideoMirroring) {
            connection.automaticallyAdjustsVideoMirroring = NO;
            connection.videoMirrored = NO;
        }
        if (![device lockForConfiguration:NULL]) {
            return NULL;
        }
        @try {
            device.activeFormat = selected;
            device.activeVideoMinFrameDuration = duration;
            device.activeVideoMaxFrameDuration = duration;
            // Starting the session with the device unlocked can restore its preset.
            [session startRunning];
        } @catch (NSException *exception) {
            return NULL;
        } @finally {
            [device unlockForConfiguration];
        }
        if (!session.running) {
            return NULL;
        }

        PodeTelarCamera *capture = [[PodeTelarCamera alloc] init];
        capture.session = session;
        capture.output = output;
        capture.frames = dispatch_queue_create("app.podetelar.camera", DISPATCH_QUEUE_SERIAL);
        capture.context = context;
        capture.callback = callback;
        capture.width = width;
        capture.height = height;
        [output setSampleBufferDelegate:capture queue:capture.frames];
        return (__bridge_retained void *)capture;
    }
}

void podetelar_camera_stop(void *handle) {
    @autoreleasepool {
        PodeTelarCamera *capture = (__bridge_transfer PodeTelarCamera *)handle;
        [capture.output setSampleBufferDelegate:nil queue:NULL];
        [capture.session stopRunning];
        dispatch_sync(capture.frames, ^{});
    }
}
