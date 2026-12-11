import SwiftUI
import HealthKit
import UserNotifications

private struct EditableProfile {
    var sex: String
    var age: Double
    var heightCm: Double
    var weightKg: Double
    var ringSize: Double

    init(_ profile: Profile?) {
        sex = profile?.sex ?? "M"
        age = profile?.age ?? 30
        heightCm = (profile?.height_m ?? 1.78) * 100
        weightKg = profile?.weight_kg ?? 75
        ringSize = profile?.ring_size ?? 10
    }
}

private enum ProfileStore {
    static var url: URL { DB.url.deletingLastPathComponent().appendingPathComponent("profile.json") }

    static func save(_ p: EditableProfile) throws {
        let object: [String: Any] = [
            "sex": p.sex, "age": p.age, "height_m": p.heightCm / 100,
            "weight_kg": p.weightKg, "ring_size": p.ringSize,
        ]
        let data = try JSONSerialization.data(withJSONObject: object, options: [.prettyPrinted, .sortedKeys])
        try data.write(to: url, options: .atomic)
    }
}

private struct HealthProfile {
    var sex: String?
    var age: Double?
    var heightCm: Double?
    var weightKg: Double?
}

private enum HealthProfileImporter {
    static func load(completion: @escaping (Result<HealthProfile, Error>) -> Void) {
        guard HKHealthStore.isHealthDataAvailable() else {
            completion(.failure(NSError(domain: "open_oura", code: 1,
                                        userInfo: [NSLocalizedDescriptionKey: "Apple Health is unavailable on this device."])))
            return
        }
        let store = HKHealthStore()
        let dob = HKObjectType.characteristicType(forIdentifier: .dateOfBirth)!
        let biologicalSex = HKObjectType.characteristicType(forIdentifier: .biologicalSex)!
        let height = HKObjectType.quantityType(forIdentifier: .height)!
        let mass = HKObjectType.quantityType(forIdentifier: .bodyMass)!
        let read: Set<HKObjectType> = [dob, biologicalSex, height, mass]
        store.requestAuthorization(toShare: [], read: read) { granted, error in
            if let error { DispatchQueue.main.async { completion(.failure(error)) }; return }
            guard granted else {
                let e = NSError(domain: "open_oura", code: 2,
                                userInfo: [NSLocalizedDescriptionKey: "Apple Health access was not granted."])
                DispatchQueue.main.async { completion(.failure(e)) }
                return
            }

            var result = HealthProfile()
            if let birth = try? store.dateOfBirthComponents().date {
                result.age = Double(Calendar.current.dateComponents([.year], from: birth, to: Date()).year ?? 0)
            }
            if let value = try? store.biologicalSex().biologicalSex {
                switch value {
                case .female: result.sex = "F"
                case .male: result.sex = "M"
                case .other: result.sex = "O"
                default: break
                }
            }

            let group = DispatchGroup()
            func latest(_ type: HKQuantityType, unit: HKUnit, assign: @escaping (Double) -> Void) {
                group.enter()
                let sort = NSSortDescriptor(key: HKSampleSortIdentifierEndDate, ascending: false)
                let query = HKSampleQuery(sampleType: type, predicate: nil, limit: 1,
                                          sortDescriptors: [sort]) { _, samples, _ in
                    if let sample = samples?.first as? HKQuantitySample {
                        assign(sample.quantity.doubleValue(for: unit))
                    }
                    group.leave()
                }
                store.execute(query)
            }
            latest(height, unit: .meterUnit(with: .centi)) { result.heightCm = $0 }
            latest(mass, unit: .gramUnit(with: .kilo)) { result.weightKg = $0 }
            group.notify(queue: .main) { completion(.success(result)) }
        }
    }
}

struct ProfileSettingsView: View {
    @Environment(\.dismiss) private var dismiss
    @State private var profile: EditableProfile
    @State private var importing = false
    @State private var message: String?
    @ObservedObject private var health = HealthExport.shared
    @ObservedObject private var battery = BatteryAlert.shared
    let onSaved: () -> Void

    init(profile: Profile?, onSaved: @escaping () -> Void) {
        _profile = State(initialValue: EditableProfile(profile))
        self.onSaved = onSaved
    }

    var body: some View {
        NavigationStack {
            Form {
                Section {
                    Picker("Biological sex", selection: $profile.sex) {
                        Text("Female").tag("F")
                        Text("Male").tag("M")
                        Text("Other").tag("O")
                    }
                    TextField("Age", value: $profile.age, format: .number.precision(.fractionLength(0...1)))
                        .keyboardType(.decimalPad)
                    TextField("Height (cm)", value: $profile.heightCm, format: .number.precision(.fractionLength(0...1)))
                        .keyboardType(.decimalPad)
                    TextField("Weight (kg)", value: $profile.weightKg, format: .number.precision(.fractionLength(0...1)))
                        .keyboardType(.decimalPad)
                    TextField("Ring size", value: $profile.ringSize, format: .number.precision(.fractionLength(0...1)))
                        .keyboardType(.decimalPad)
                } header: {
                    Text("Your data")
                } footer: {
                    Text("Stored only on this iPhone and used by the cardiovascular and activity calculations.")
                }

                Section {
                    Button {
                        importing = true; message = nil
                        HealthProfileImporter.load { result in
                            importing = false
                            switch result {
                            case .success(let health):
                                if let v = health.sex { profile.sex = v }
                                if let v = health.age, v > 0 { profile.age = v }
                                if let v = health.heightCm { profile.heightCm = v }
                                if let v = health.weightKg { profile.weightKg = v }
                                message = "Imported available values from Apple Health."
                            case .failure(let error): message = error.localizedDescription
                            }
                        }
                    } label: {
                        HStack {
                            Label("Import from Apple Health", systemImage: "heart.text.square")
                            Spacer()
                            if importing { ProgressView() }
                        }
                    }
                    .disabled(importing)
                    if let message { Text(message).font(.footnote).foregroundStyle(Obs.ink2) }
                }

                Section {
                    Toggle("Write ring data to Apple Health", isOn: Binding(
                        get: { health.enabled },
                        set: { health.setEnabled($0, summary: SummaryCache.load()) }
                    ))
                    if !health.status.isEmpty {
                        Text(health.status).font(.footnote).foregroundStyle(Obs.ink2)
                    }
                    if health.enabled {
                        Button("Remove Open Oura samples from Health") {
                            health.removeExportedSamples()
                        }
                        .foregroundStyle(Obs.bad)
                    }
                } header: {
                    Text("Apple Health")
                } footer: {
                    Text("Exports workouts (and removes ones the ring no longer detects), sleep stages, heart rate, HRV, resting HR, steps, active calories, and distance. Data stays on this iPhone.")
                }

                Section {
                    Toggle("Notify when the battery is low", isOn: Binding(
                        get: { battery.enabled },
                        set: { battery.setEnabled($0) }
                    ))
                    if battery.enabled {
                        Stepper(value: $battery.threshold, in: 5...50, step: 5) {
                            Text("Below \(battery.threshold)%")
                        }
                    }
                    if !battery.status.isEmpty {
                        Text(battery.status).font(.footnote).foregroundStyle(Obs.ink2)
                    }
                } header: {
                    Text("Ring battery")
                } footer: {
                    Text("Once per charge, when a sync brings a reading below the level. The Mac agent and the web dashboard use the same rule.")
                }
            }
            .scrollContentBackground(.hidden)
            .background(Obs.canvas.ignoresSafeArea())
            .navigationTitle("profile")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel") { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save") {
                        do {
                            try ProfileStore.save(profile)
                            onSaved()
                            dismiss()
                        } catch { message = "Could not save: \(error.localizedDescription)" }
                    }
                }
            }
        }
    }
}

/// Low ring battery: a local notification once the newest reading drops below the
/// threshold, then quiet until a reading `rearmMargin` above it shows the ring was
/// charged. The same rule as `oura agent` and the web dashboard
/// (crates/oura-cli/src/battery.rs); defaults 20 % and 10 points there too.
final class BatteryAlert: NSObject, ObservableObject, UNUserNotificationCenterDelegate {
    static let shared = BatteryAlert()
    static let defaultThreshold = 20
    static let rearmMargin = 10
    private static let enabledKey = "battery.alert.enabled"
    private static let thresholdKey = "battery.alert.pct"
    private static let armedKey = "battery.alert.armed"

    @Published var enabled: Bool {
        didSet { UserDefaults.standard.set(enabled, forKey: Self.enabledKey) }
    }
    /// A new threshold gets a fresh alert.
    @Published var threshold: Int {
        didSet {
            UserDefaults.standard.set(threshold, forKey: Self.thresholdKey)
            armed = true
        }
    }
    @Published var status: String = ""

    private var armed: Bool {
        get { UserDefaults.standard.object(forKey: Self.armedKey) as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: Self.armedKey) }
    }

    private override init() {
        let defaults = UserDefaults.standard
        enabled = defaults.object(forKey: Self.enabledKey) as? Bool ?? true
        let saved = defaults.integer(forKey: Self.thresholdKey)
        threshold = saved > 0 ? saved : Self.defaultThreshold
        super.init()
        // show the banner even while the app is open (it usually is, after a sync)
        UNUserNotificationCenter.current().delegate = self
    }

    func setEnabled(_ on: Bool) {
        enabled = on
        status = ""
        guard on else { return }
        armed = true
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, _ in
            DispatchQueue.main.async {
                self.status = granted ? "" : "Notifications are off for this app in Settings › Notifications."
            }
        }
    }

    /// After a new summary: notify if the battery has dropped below the threshold.
    func check(_ summary: Summary) {
        guard enabled, let pct = summary.device?.battery_pct else { return }
        if pct < threshold {
            guard armed else { return }
            armed = false
            post(pct)
        } else if pct >= threshold + Self.rearmMargin {
            armed = true
        }
    }

    private func post(_ pct: Int) {
        let center = UNUserNotificationCenter.current()
        // asks the first time; afterwards it just reports the current setting
        center.requestAuthorization(options: [.alert, .sound]) { granted, _ in
            guard granted else { return }
            let content = UNMutableNotificationContent()
            content.title = "Ring battery low: \(pct)%"
            content.body = "Charge your Oura ring soon so it keeps tracking."
            content.sound = .default
            // one identifier: a new alert replaces the last instead of stacking
            center.add(UNNotificationRequest(identifier: "oura.battery.low", content: content, trigger: nil))
        }
    }

    func userNotificationCenter(_ center: UNUserNotificationCenter,
                                willPresent notification: UNNotification,
                                withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void) {
        completionHandler([.banner, .list, .sound])
    }
}
