import SwiftUI

// Activity type → a clean SF Symbol. Keyword-matched so the ~40 AAD behaviour labels all
// resolve to a sensible figure.* glyph; unknowns fall back to a neutral cardio symbol.
func activitySymbol(_ label: String) -> String {
    let l = label.lowercased()
    switch true {
    case l.contains("run"): return "figure.run"
    case l.contains("walk"): return "figure.walk"
    case l.contains("hik"): return "figure.hiking"
    case l.contains("cycl"), l.contains("bik"): return "figure.outdoor.cycle"
    case l.contains("swim"): return "figure.pool.swim"
    case l.contains("row"): return "figure.rower"
    case l.contains("core"): return "figure.core.training"
    case l.contains("strength"): return "figure.strengthtraining.traditional"
    case l.contains("cross train"): return "figure.cross.training"
    case l.contains("yoga"): return "figure.yoga"
    case l.contains("pilates"): return "figure.pilates"
    case l.contains("hiit"), l.contains("interval"): return "figure.highintensity.intervaltraining"
    case l.contains("elliptical"): return "figure.elliptical"
    case l.contains("box"): return "figure.boxing"
    case l.contains("martial"): return "figure.martial.arts"
    case l.contains("danc"): return "figure.dance"
    case l.contains("basketball"): return "figure.basketball"
    case l.contains("soccer"): return "figure.soccer"
    case l.contains("football"): return "figure.american.football"
    case l.contains("baseball"): return "figure.baseball"
    case l.contains("volleyball"): return "figure.volleyball"
    case l.contains("tennis"), l.contains("padel"), l.contains("badminton"): return "figure.tennis"
    case l.contains("hockey"): return "figure.hockey"
    case l.contains("surf"): return "figure.surfing"
    case l.contains("snowboard"): return "figure.snowboarding"
    case l.contains("ski"): return "figure.skiing.crosscountry"
    case l.contains("horse"): return "figure.equestrian.sports"
    case l.contains("stretch"): return "figure.flexibility"
    case l.contains("climb"): return "figure.climbing"
    case l.contains("golf"): return "figure.golf"
    case l.contains("meditat"): return "figure.mind.and.body"
    case l.contains("fitness"): return "figure.strengthtraining.functional"
    default: return "figure.mixed.cardio"
    }
}

// Capitalise an activity label's first letter for display.
func actLabel(_ s: String) -> String { s.isEmpty ? s : s.prefix(1).uppercased() + s.dropFirst() }

// A labelled activity/workout row: clean SF Symbol + name, duration + start time.
struct SessionRow: View {
    let label: String
    let durationMin: Int
    let startHM: String
    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: activitySymbol(label)).font(.system(size: 14))
                .foregroundStyle(Obs.ink2).frame(width: 20)
            Text(actLabel(label)).font(Obs.mono(13, .medium)).foregroundStyle(Obs.ink)
            Spacer()
            Text("\(durationMin) min").font(Obs.mono(12)).foregroundStyle(Obs.ink2)
            Text(startHM).font(Obs.mono(11)).foregroundStyle(Obs.muted)
        }
    }
}

// ── reusable readout + chart components ───────────────────────────────────────
struct Sparkline: View {
    let series: [Double]
    var accent: Color = Obs.chart
    var baseline: Double? = nil

    var body: some View {
        Canvas { ctx, size in
            let values = series.filter(\.isFinite)
            guard values.count > 1 else { return }
            let lo = values.min()!, hi = values.max()!
            let observedSpan = hi - lo
            let padding = max(observedSpan, 1e-6) * 0.12
            let domainLo = lo - padding
            let domainSpan = max(observedSpan + padding * 2, 1e-6)
            let inset: CGFloat = 2.5
            let chartHeight = max(1, size.height - inset * 2)
            let points = values.enumerated().map { index, value in
                let normalized = observedSpan <= 1e-6 ? 0.5 : (value - domainLo) / domainSpan
                return CGPoint(
                    x: inset + (size.width - inset * 2) * CGFloat(index) / CGFloat(values.count - 1),
                    y: inset + chartHeight * (1 - CGFloat(normalized))
                )
            }

            // A reference line is useful when the summary has a real baseline. Keep it
            // inside the observed domain rather than stretching the chart to manufacture
            // visual movement around an off-screen reference.
            if let baseline, baseline.isFinite, baseline >= lo, baseline <= hi {
                let y = inset + chartHeight * (1 - CGFloat((baseline - domainLo) / domainSpan))
                var reference = Path()
                reference.move(to: CGPoint(x: inset, y: y))
                reference.addLine(to: CGPoint(x: size.width - inset, y: y))
                ctx.stroke(reference, with: .color(Obs.trace.opacity(0.55)),
                           style: StrokeStyle(lineWidth: 0.65, dash: [2.5, 3]))
            }

            // Monotone cubic interpolation rounds the joins without overshooting the
            // measured points. It is smoother than a polyline but does not invent peaks.
            let path = monotonePath(points)
            ctx.stroke(path, with: .color(accent.opacity(0.10)),
                       style: StrokeStyle(lineWidth: 4, lineCap: .round, lineJoin: .round))
            ctx.stroke(path, with: .color(accent.opacity(0.86)),
                       style: StrokeStyle(lineWidth: 1.25, lineCap: .round, lineJoin: .round))

            for (index, point) in points.enumerated() {
                let isLatest = index == points.count - 1
                let radius: CGFloat = isLatest ? 2.2 : 1.7
                let dot = CGRect(x: point.x - radius, y: point.y - radius,
                                 width: radius * 2, height: radius * 2)
                // Real samples remain visible as quiet solid marks; the smooth path is
                // only interpolation between them. The latest point is slightly stronger
                // so the direction of time stays clear without a separate axis label.
                ctx.fill(Path(ellipseIn: dot),
                         with: .color(accent.opacity(isLatest ? 0.90 : 0.52)))
            }
        }
        .frame(height: 22)
        .accessibilityHidden(true)
    }
}

/// Fritsch-Carlson-style tangents. Sign changes flatten the tangent, and the
/// slope limiter keeps each Bézier segment inside its data interval.
private func monotonePath(_ points: [CGPoint]) -> Path {
    guard points.count > 1 else { return Path() }
    let deltas = (0..<(points.count - 1)).compactMap { index -> CGFloat? in
        let dx = points[index + 1].x - points[index].x
        guard abs(dx) > 1e-6 else { return nil }
        return (points[index + 1].y - points[index].y) / dx
    }
    guard deltas.count == points.count - 1 else {
        var path = Path()
        path.move(to: points[0])
        for p in points.dropFirst() { path.addLine(to: p) }
        return path
    }
    var tangents = Array(repeating: CGFloat.zero, count: points.count)
    tangents[0] = deltas[0]
    tangents[points.count - 1] = deltas[deltas.count - 1]
    if points.count > 2 {
        for index in 1..<(points.count - 1) {
            tangents[index] = deltas[index - 1] * deltas[index] <= 0
                ? 0
                : (deltas[index - 1] + deltas[index]) / 2
        }
    }
    for index in deltas.indices {
        if deltas[index] == 0 {
            tangents[index] = 0
            tangents[index + 1] = 0
            continue
        }
        let a = tangents[index] / deltas[index]
        let b = tangents[index + 1] / deltas[index]
        let magnitude = a * a + b * b
        if magnitude > 9 {
            let scale = 3 / sqrt(magnitude)
            tangents[index] = scale * a * deltas[index]
            tangents[index + 1] = scale * b * deltas[index]
        }
    }

    var path = Path()
    path.move(to: points[0])
    for index in 0..<(points.count - 1) {
        let width = points[index + 1].x - points[index].x
        path.addCurve(
            to: points[index + 1],
            control1: CGPoint(x: points[index].x + width / 3,
                              y: points[index].y + tangents[index] * width / 3),
            control2: CGPoint(x: points[index + 1].x - width / 3,
                              y: points[index + 1].y - tangents[index + 1] * width / 3)
        )
    }
    return path
}

// A vitals readout: big mono value, unit, delta vs baseline, sparkline.
struct VitalCell: View {
    let tag: String
    let value: String
    let unit: String
    var delta: Double? = nil
    var series: [Double] = []
    var baseline: Double? = nil
    var deltaGoodWhenPositive = true
    var detail: String? = nil
    var action: (() -> Void)? = nil
    var body: some View {
        let tone = Obs.tone(delta: delta, goodWhenPositive: deltaGoodWhenPositive)
        let stack = VStack(alignment: .leading, spacing: 6) {
            HStack {
                ObsTag(tag)
                if action != nil {
                    Spacer(minLength: 0)
                    Image(systemName: "chevron.right").font(.system(size: 10)).foregroundStyle(Obs.trace)
                }
            }
            HStack(alignment: .firstTextBaseline, spacing: 4) {
                Text(value).font(Obs.mono(26, .medium)).foregroundStyle(Obs.ink).monospacedDigit()
                Text(unit).font(Obs.mono(11)).foregroundStyle(Obs.ink2)
            }
            if let d = delta {
                Text("\(d >= 0 ? "+" : "")\(d, specifier: "%.0f")% vs base")
                    .font(Obs.mono(10))
                    .foregroundStyle(tone)
            }
            if let detail {
                Text(detail).font(Obs.mono(10)).foregroundStyle(Obs.ink2)
            }
            if series.count > 1 {
                Sparkline(series: series, accent: tone, baseline: baseline)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        if let action {
            Button(action: action) { stack.contentShape(Rectangle()) }
                .buttonStyle(.plain)
                .accessibilityLabel("\(tag) \(value) \(unit)")
                .accessibilityHint("Shows the trend over time")
                .accessibilityIdentifier("vital-\(tag)")
        } else {
            stack
        }
    }
}

enum VitalPeriod: String, CaseIterable {
    case d1 = "1d", w1 = "1w", m1 = "1m", m3 = "3m", m6 = "6m", y1 = "1y"
    /// Days in the window. 1d shows the latest night's own readings instead.
    var days: Int {
        switch self {
        case .d1: return 1
        case .w1: return 7
        case .m1: return 30
        case .m3: return 91
        case .m6: return 182
        case .y1: return 365
        }
    }
}

private enum YMD {
    static let utc: Calendar = {
        var c = Calendar(identifier: .gregorian)
        c.timeZone = TimeZone(identifier: "UTC")!
        return c
    }()
    static let fmt: DateFormatter = {
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.timeZone = TimeZone(identifier: "UTC")
        f.dateFormat = "yyyy-MM-dd"
        return f
    }()
    static func date(_ s: String) -> Date? { fmt.date(from: s) }
    static func string(_ d: Date) -> String { fmt.string(from: d) }
    static func short(_ s: String) -> String { String(s.suffix(5)) }
}

struct ChartPoint { let x: Double; let value: Double }

// A vital's history: 1d is the latest night's readings, 1w…1y one value per day.
// Same ranges and rules as the web dashboard's metric dialog (openMetric in app.js).
struct VitalTrendView: View {
    let s: Summary
    let kind: VitalKind
    @Environment(\.dismiss) private var dismiss
    @State private var period: VitalPeriod = .m1

    private var all: [DatedVital] { kind.series(in: s) }

    /// Inclusive window ending on the latest sample, not wall-clock today — so a
    /// ring that last synced weeks ago still has a chart to look at.
    private var window: (start: String, end: String)? {
        guard let end = all.last?.date, let endDate = YMD.date(end),
              let startDate = YMD.utc.date(byAdding: .day, value: -(period.days - 1), to: endDate)
        else { return nil }
        return (YMD.string(startDate), end)
    }

    private var points: [DatedVital] {
        guard let window else { return [] }
        return all.filter { $0.date >= window.start && $0.date <= window.end }
    }

    /// The night behind the latest value, for the 1d view.
    private var night: NightRow? { all.last.flatMap { s.night(forDay: $0.date) } }

    var body: some View {
        NavigationStack {
            ZStack {
                Obs.canvas.ignoresSafeArea()
                ScrollView {
                    VStack(alignment: .leading, spacing: 22) {
                        Text(kind.caption).font(Obs.prose(14)).foregroundStyle(Obs.ink2)
                            .fixedSize(horizontal: false, vertical: true)
                        // Heart rate is the one vital with all-day coverage, so it gets
                        // the hour-by-hour range view above the nightly trend.
                        if kind == .heartRate {
                            HourlyHeartRateSection()
                            ObsTag("nightly resting", icon: "moon.fill")
                        }
                        Picker("Period", selection: $period) {
                            ForEach(VitalPeriod.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                        }
                        .pickerStyle(.segmented)
                        if all.isEmpty {
                            Text(kind == .vascularAge
                                 ? "No daily estimates yet. They need the cardio PPG feature and a new sync."
                                 : "No readings yet.")
                                .font(Obs.mono(12)).foregroundStyle(Obs.ink2)
                        } else if period == .d1 {
                            dayView
                        } else {
                            trendView
                        }
                    }
                    .padding(24)
                }
            }
            .navigationTitle(kind.title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .topBarTrailing) { Button("Done") { dismiss() } } }
        }
    }

    @ViewBuilder private var trendView: some View {
        if let last = points.last { headline(last) }
        let chartPoints = points.compactMap { p in
            YMD.date(p.date).map { ChartPoint(x: $0.timeIntervalSince1970, value: p.value) }
        }
        if chartPoints.count > 1, let window,
           let t0 = YMD.date(window.start)?.timeIntervalSince1970,
           let t1 = YMD.date(window.end)?.timeIntervalSince1970 {
            // a missed night breaks the line rather than being drawn through
            VitalTrendChart(points: chartPoints, x0: t0, x1: t1, gap: 86_400 * 1.5,
                            labels: dayLabels(window), reference: kind.reference(in: s),
                            accent: accent, decimals: kind.decimals, dots: period.days <= 31)
            stats(points.map(\.value), count: kind.countLabel)
        } else {
            Text("Not enough \(kind.countLabel) in this period yet.")
                .font(Obs.mono(12)).foregroundStyle(Obs.ink2)
        }
    }

    @ViewBuilder private var dayView: some View {
        if let last = all.last { headline(last) }
        let lane = night.flatMap { kind.lane($0) } ?? []
        let readings = lane.compactMap { $0.count == 2 ? ChartPoint(x: $0[0], value: $0[1]) : nil }
        if readings.count > 1, let night, let u0 = night.start_unix, let u1 = night.end_unix {
            ObsTag(kind.laneTitle, icon: "moon.fill")
            VitalTrendChart(points: readings, x0: Double(u0), x1: Double(u1), gap: 15 * 60,
                            labels: [night.start ?? "", night.end ?? ""],
                            reference: kind == .heartRate ? nil : kind.reference(in: s),
                            accent: accent, decimals: kind.decimals, dots: false)
            stats(readings.map(\.value), count: "readings")
        } else if kind == .efficiency, let night, let stages = night.hypnogram, !stages.isEmpty {
            ObsTag("sleep stages", icon: "moon.fill")
            Hypnogram(stages: stages, height: 80)
            HStack {
                Text(night.start ?? "")
                Spacer()
                Text(night.end ?? "")
            }
            .font(Obs.mono(10)).foregroundStyle(Obs.ink2)
        } else {
            Text(kind == .vascularAge
                 ? "One estimate per day, from that day's pulse readings. Pick a longer range to see the trend."
                 : "No overnight readings for this night. Pick a longer range to see the trend.")
                .font(Obs.prose(14)).foregroundStyle(Obs.ink2)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func headline(_ last: DatedVital) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(format(last.value)).font(Obs.mono(34, .medium)).foregroundStyle(Obs.ink)
                Text(kind.unit).font(Obs.mono(14)).foregroundStyle(Obs.ink2)
            }
            HStack(spacing: 8) {
                Text(last.date).font(Obs.mono(12)).foregroundStyle(Obs.muted)
                if let ref = kind.reference(in: s) {
                    let diff = last.value - ref.value
                    Text("\(diff >= 0 ? "+" : "−")\(format(abs(diff))) \(kind.unit) vs \(ref.label)")
                        .font(Obs.mono(12)).foregroundStyle(accent)
                }
            }
        }
    }

    private func stats(_ values: [Double], count: String) -> some View {
        let avg = values.reduce(0, +) / Double(max(values.count, 1))
        return VStack(spacing: 10) {
            ObsStat(label: "average", value: "\(format(avg)) \(kind.unit)")
            if let lo = values.min() { ObsStat(label: "low", value: "\(format(lo)) \(kind.unit)") }
            if let hi = values.max() { ObsStat(label: "high", value: "\(format(hi)) \(kind.unit)") }
            ObsStat(label: count, value: "\(values.count)")
        }
        .obsCard()
    }

    private func dayLabels(_ window: (start: String, end: String)) -> [String] {
        guard let a = YMD.date(window.start), let b = YMD.date(window.end), b > a else {
            return [YMD.short(window.start), YMD.short(window.end)]
        }
        let mid = YMD.string(Date(timeIntervalSince1970: (a.timeIntervalSince1970 + b.timeIntervalSince1970) / 2))
        if mid == window.start || mid == window.end { return [YMD.short(window.start), YMD.short(window.end)] }
        return [YMD.short(window.start), YMD.short(mid), YMD.short(window.end)]
    }

    /// Tone of the latest value against the reference line.
    private var accent: Color {
        guard let last = all.last, let ref = kind.reference(in: s), ref.value > 0 else {
            return Obs.tone(delta: nil, goodWhenPositive: kind.goodWhenPositive)
        }
        return Obs.tone(delta: (last.value - ref.value) / ref.value * 100,
                        goodWhenPositive: kind.goodWhenPositive)
    }

    private func format(_ v: Double) -> String {
        kind.decimals > 0 ? String(format: "%.\(kind.decimals)f", v) : "\(Int(v.rounded()))"
    }
}

private struct VitalTrendChart: View {
    let points: [ChartPoint]
    let x0: Double
    let x1: Double
    /// Points further apart than this (in x units) are not joined.
    let gap: Double
    /// Spread evenly under the plot.
    let labels: [String]
    let reference: (value: Double, label: String)?
    let accent: Color
    let decimals: Int
    let dots: Bool

    var body: some View {
        let values = points.map(\.value) + (reference.map { [$0.value] } ?? [])
        let lo = values.min() ?? 0
        let hi = values.max() ?? 1
        let pad = max(hi - lo, 1e-6) * 0.12
        let domainLo = lo - pad
        let domainHi = hi + pad
        let span = max(domainHi - domainLo, 1e-6)
        let xSpan = max(x1 - x0, 1)
        return VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .top, spacing: 8) {
                VStack(alignment: .trailing, spacing: 0) {
                    Text(tick(domainHi)).font(Obs.mono(9)).foregroundStyle(Obs.muted)
                    Spacer()
                    Text(tick((domainLo + domainHi) / 2)).font(Obs.mono(9)).foregroundStyle(Obs.muted)
                    Spacer()
                    Text(tick(domainLo)).font(Obs.mono(9)).foregroundStyle(Obs.muted)
                }
                .frame(width: 36)
                Canvas { ctx, size in
                    for fraction in [0.0, 0.5, 1.0] {
                        let y = size.height * CGFloat(fraction)
                        var grid = Path()
                        grid.move(to: CGPoint(x: 0, y: y))
                        grid.addLine(to: CGPoint(x: size.width, y: y))
                        ctx.stroke(grid, with: .color(Obs.trace.opacity(0.4)), lineWidth: 0.5)
                    }
                    func pt(_ p: ChartPoint) -> CGPoint {
                        CGPoint(x: size.width * CGFloat((p.x - x0) / xSpan),
                                y: size.height * (1 - CGFloat((p.value - domainLo) / span)))
                    }
                    if let reference, reference.value.isFinite {
                        let y = size.height * (1 - CGFloat((reference.value - domainLo) / span))
                        var line = Path()
                        line.move(to: CGPoint(x: 0, y: y))
                        line.addLine(to: CGPoint(x: size.width, y: y))
                        ctx.stroke(line, with: .color(Obs.ink.opacity(0.35)),
                                   style: StrokeStyle(lineWidth: 1, dash: [4, 4]))
                    }
                    // runs of points no further apart than `gap`; gaps stay gaps
                    var runs: [[CGPoint]] = []
                    var previousX: Double?
                    for p in points {
                        if let px = previousX, p.x - px <= gap {
                            runs[runs.count - 1].append(pt(p))
                        } else {
                            runs.append([pt(p)])
                        }
                        previousX = p.x
                    }
                    for run in runs {
                        let line = monotonePath(run)
                        ctx.stroke(line, with: .color(accent.opacity(0.12)),
                                   style: StrokeStyle(lineWidth: 5, lineCap: .round, lineJoin: .round))
                        ctx.stroke(line, with: .color(accent),
                                   style: StrokeStyle(lineWidth: 1.6, lineCap: .round, lineJoin: .round))
                        // a lone point has no line, so it always gets its dot
                        guard dots || run.count == 1 else { continue }
                        for p in run {
                            let r: CGFloat = 2.4
                            ctx.fill(Path(ellipseIn: CGRect(x: p.x - r, y: p.y - r, width: r * 2, height: r * 2)),
                                     with: .color(accent.opacity(0.8)))
                        }
                    }
                    if let last = points.last {
                        let p = pt(last), r: CGFloat = 3.2
                        ctx.fill(Path(ellipseIn: CGRect(x: p.x - r, y: p.y - r, width: r * 2, height: r * 2)),
                                 with: .color(accent))
                    }
                }
                .frame(height: 200)
                .accessibilityLabel("Trend from \(labels.first ?? "") to \(labels.last ?? "")")
            }
            HStack(spacing: 0) {
                ForEach(Array(labels.enumerated()), id: \.offset) { index, label in
                    if index > 0 { Spacer(minLength: 4) }
                    Text(label).font(Obs.mono(10)).foregroundStyle(Obs.ink2)
                }
            }
            .padding(.leading, 44)
            if let reference {
                HStack(spacing: 5) {
                    Rectangle().fill(Obs.ink.opacity(0.35)).frame(width: 16, height: 1)
                    Text("\(reference.label) \(tick(reference.value))").font(Obs.mono(10)).foregroundStyle(Obs.ink2)
                }
            }
        }
    }

    private func tick(_ v: Double) -> String {
        decimals > 0 ? String(format: "%.\(decimals)f", v) : "\(Int(v.rounded()))"
    }
}

// Sleep-stage hypnogram: one ink hue, height encoding the stage (deep full →
// wake short) so the night reads without a rainbow.
struct Hypnogram: View {
    let stages: [Int]
    var height: CGFloat = 40
    var body: some View {
        Canvas { ctx, size in
            guard !stages.isEmpty else { return }
            let w = size.width / CGFloat(stages.count)
            for (i, s) in stages.enumerated() where (1...4).contains(s) {
                let frac: CGFloat = switch s { case 1: 1; case 2: 0.72; case 3: 0.48; default: 0.28 }
                let h = size.height * frac
                let r = CGRect(x: CGFloat(i) * w, y: size.height - h, width: w + 0.4, height: h)
                ctx.fill(Path(r), with: .color(Obs.stage(s)))
            }
        }
        .frame(height: height)
        .clipShape(RoundedRectangle(cornerRadius: 4))
    }
}

// Continuous movement ridge from the 96 × 15-min MET-above-rest buckets — the web
// actogram's ridge, model-free (computed from raw MET). One day's profile.
struct MovementRidge: View {
    let profile: [Double]
    var height: CGFloat = 44
    var body: some View {
        Canvas { ctx, size in
            guard profile.count > 1 else { return }
            let peak = max(profile.max() ?? 1, 0.5)
            let n = profile.count
            func pt(_ i: Int) -> CGPoint {
                CGPoint(x: size.width * CGFloat(i) / CGFloat(n - 1),
                        y: size.height * (1 - CGFloat(min(1, profile[i] / peak))))
            }
            var area = Path(); area.move(to: CGPoint(x: 0, y: size.height))
            for i in 0..<n { area.addLine(to: pt(i)) }
            area.addLine(to: CGPoint(x: size.width, y: size.height)); area.closeSubpath()
            ctx.fill(area, with: .color(Obs.chart.opacity(0.14)))
            var line = Path(); line.move(to: pt(0))
            for i in 1..<n { line.addLine(to: pt(i)) }
            ctx.stroke(line, with: .color(Obs.chart.opacity(0.85)), style: .init(lineWidth: 1.2, lineJoin: .round))
        }
        .frame(height: height)
    }
}
