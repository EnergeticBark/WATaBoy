use hw_constants::SCREEN_SIZE;

pub struct Lcd {
    // Buffer of greyscale pixel values, i.e. what the PPU would output to the LCD.
    pub buffer: Vec<u8>,
    cursor: usize,
}

impl Lcd {
    pub fn push_pixel(&mut self, pixel: u8) {
        let greyscale = 255 - pixel * 85;
        self.buffer[self.cursor] = greyscale;
        self.cursor += 1;
        self.cursor %= SCREEN_SIZE;
    }
    
    pub fn new_frame(&mut self) {
        self.cursor = 0;
    }
}

impl Default for Lcd {
    fn default() -> Self {
        Self {
            buffer: vec![0; SCREEN_SIZE],
            cursor: 0,
        }
    }
}
