fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        // The server is only used by the tests
        .server_mod_attribute("command", "#[cfg(test)]")
        .compile_protos(&["proto/command.proto"], &["proto"])?;
    Ok(())
}
