fn main() {
    embuild::espidf::sysenv::output();

    // QEMU does not emulate the SAR ADC: the startup constructor that calibrates it (esp_adc, pulled in by the
    // IDF libraries) polls the converter for ever. The qemu feature replaces the calibration with an empty function.
    if std::env::var_os("CARGO_FEATURE_QEMU").is_some() {
        println!("cargo:rustc-link-arg=-Wl,--wrap=adc_calc_hw_calibration_code");
    }
}
