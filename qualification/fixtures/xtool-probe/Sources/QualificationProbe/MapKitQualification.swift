#if QUALIFICATION_MAPKIT
import CoreLocation
import Foundation
@preconcurrency import MapKit
import SwiftUI
import UIKit

@MainActor
struct MapKitQualificationView: View {
    @StateObject private var probe = MapKitProbe()

    var body: some View {
        VStack(spacing: 12) {
            Text("MapKit qualification")
            Text("MapKit: \(probe.results.status)")
                .accessibilityIdentifier("mapkit-qualification-status")
            QualificationMapView(probe: probe)
                .frame(width: 320, height: 240)
                .accessibilityIdentifier("qualification-map-view")
        }
        .padding(16)
    }
}

@MainActor
private struct QualificationMapView: UIViewRepresentable {
    let probe: MapKitProbe

    func makeCoordinator() -> MapKitProbe {
        probe
    }

    func makeUIView(context: Context) -> MKMapView {
        let mapView = MKMapView(frame: CGRect(x: 0, y: 0, width: 320, height: 240))
        mapView.delegate = context.coordinator
        mapView.isScrollEnabled = true
        mapView.isZoomEnabled = true
        mapView.showsCompass = true
        let center = CLLocationCoordinate2D(latitude: 37.3346, longitude: -122.0090)
        let region = MKCoordinateRegion(
            center: center,
            span: MKCoordinateSpan(latitudeDelta: 0.05, longitudeDelta: 0.05)
        )
        mapView.setRegion(region, animated: false)

        let pinA = MKPointAnnotation()
        pinA.title = "Qualification Pin A"
        pinA.subtitle = "Cupertino"
        pinA.coordinate = center

        let pinB = MKPointAnnotation()
        pinB.title = "Qualification Pin B"
        pinB.subtitle = "Offset"
        pinB.coordinate = CLLocationCoordinate2D(latitude: 37.3446, longitude: -121.9990)

        mapView.addAnnotations([pinA, pinB])
        mapView.addOverlay(MKCircle(center: center, radius: 500))
        probe.scheduleEvaluation(for: mapView)
        return mapView
    }

    func updateUIView(_ uiView: MKMapView, context: Context) {}
}

@MainActor
private final class MapKitProbe: NSObject, ObservableObject, MKMapViewDelegate {
    struct Results: Encodable {
        var status = "pending"
        var annotationCount = 0
        var overlayCount = 0
        var centerLatitude = 0.0
        var centerLongitude = 0.0
        var roundTripErrorDegrees = 0.0
        var pinDistanceMeters = 0.0
        var mapRectRoundTripErrorDegrees = 0.0
        var delegateViewCalls = 0
        var delegateRendererCalls = 0
        var delegateRegionChanges = 0
        var boundsWidth = 0.0
        var boundsHeight = 0.0
        var elapsedMilliseconds = 0.0
        var error: String?
    }

    @Published private(set) var results = Results()
    private let started = ProcessInfo.processInfo.systemUptime
    private var scheduled = false

    func scheduleEvaluation(for mapView: MKMapView) {
        guard !scheduled else { return }
        scheduled = true
        persist()
        Task { @MainActor [weak self, weak mapView] in
            // Allow UIKit layout and MKMapView delegate attachment to complete.
            for _ in 0..<20 {
                if let mapView, mapView.bounds.width > 0, mapView.bounds.height > 0 {
                    break
                }
                try? await Task.sleep(for: .milliseconds(100))
            }
            try? await Task.sleep(for: .milliseconds(250))
            guard let self, let mapView else { return }
            self.evaluate(mapView)
        }
    }

    nonisolated func mapView(_ mapView: MKMapView, viewFor annotation: any MKAnnotation) -> MKAnnotationView? {
        MainActor.assumeIsolated {
            results.delegateViewCalls += 1
            let reuseID = "qualification-pin"
            let view = mapView.dequeueReusableAnnotationView(withIdentifier: reuseID) as? MKMarkerAnnotationView
                ?? MKMarkerAnnotationView(annotation: annotation, reuseIdentifier: reuseID)
            view.annotation = annotation
            view.canShowCallout = true
            return view
        }
    }

    nonisolated func mapView(_ mapView: MKMapView, rendererFor overlay: any MKOverlay) -> MKOverlayRenderer {
        MainActor.assumeIsolated {
            results.delegateRendererCalls += 1
        }
        if let circle = overlay as? MKCircle {
            let renderer = MKCircleRenderer(circle: circle)
            renderer.strokeColor = UIColor.systemBlue
            renderer.fillColor = UIColor.systemBlue.withAlphaComponent(0.15)
            renderer.lineWidth = 2
            return renderer
        }
        return MKOverlayRenderer(overlay: overlay)
    }

    nonisolated func mapView(_ mapView: MKMapView, regionDidChangeAnimated animated: Bool) {
        MainActor.assumeIsolated {
            results.delegateRegionChanges += 1
        }
    }

    private func evaluate(_ mapView: MKMapView) {
        let target = CLLocationCoordinate2D(latitude: 37.3346, longitude: -122.0090)
        let pinB = CLLocationCoordinate2D(latitude: 37.3446, longitude: -121.9990)

        // Force layout if SwiftUI has not laid out the view yet.
        mapView.layoutIfNeeded()
        // Exercise programmatic camera/region update through MKMapView.
        let updatedRegion = MKCoordinateRegion(
            center: target,
            span: MKCoordinateSpan(latitudeDelta: 0.04, longitudeDelta: 0.04)
        )
        mapView.setRegion(updatedRegion, animated: false)

        let centerPoint = mapView.convert(target, toPointTo: mapView)
        let roundTrip = mapView.convert(centerPoint, toCoordinateFrom: mapView)
        let roundTripError = max(
            abs(roundTrip.latitude - target.latitude),
            abs(roundTrip.longitude - target.longitude)
        )

        let distance = MKMapPoint(target).distance(to: MKMapPoint(pinB))
        let visibleRegion = MKCoordinateRegion(mapView.visibleMapRect)
        let rectError = max(
            abs(visibleRegion.center.latitude - target.latitude),
            abs(visibleRegion.center.longitude - target.longitude)
        )

        results.annotationCount = mapView.annotations.count
        results.overlayCount = mapView.overlays.count
        results.centerLatitude = mapView.region.center.latitude
        results.centerLongitude = mapView.region.center.longitude
        results.roundTripErrorDegrees = roundTripError
        results.pinDistanceMeters = distance
        results.mapRectRoundTripErrorDegrees = rectError
        results.boundsWidth = Double(mapView.bounds.width)
        results.boundsHeight = Double(mapView.bounds.height)
        results.elapsedMilliseconds = (ProcessInfo.processInfo.systemUptime - started) * 1000.0

        let regionMatches = abs(results.centerLatitude - target.latitude) < 0.02
            && abs(results.centerLongitude - target.longitude) < 0.02
        let distanceValid = (1200.0...1700.0).contains(distance)
        let boundsValid = results.boundsWidth >= 200.0 && results.boundsHeight >= 150.0
        let projectionValid = roundTripError.isFinite && roundTripError < 0.02
            && rectError.isFinite && rectError < 0.05

        if results.annotationCount == 2 && results.overlayCount == 1
            && regionMatches && distanceValid && boundsValid && projectionValid {
            results.status = "passed"
            results.error = nil
        } else {
            results.status = "failed"
            results.error = "MapKit invariant mismatch: annotations=\(results.annotationCount) overlays=\(results.overlayCount) region=\(regionMatches) dist=\(distance) bounds=\(results.boundsWidth)x\(results.boundsHeight) projErr=\(roundTripError) rectErr=\(rectError)"
        }
        persist()
    }

    private func persist() {
        do {
            let output = URL.documentsDirectory.appendingPathComponent("qualification-mapkit.json")
            try JSONEncoder().encode(results).write(to: output, options: .atomic)
        } catch {
            print("Unable to write MapKit observation: \(error)")
        }
    }
}
#endif
