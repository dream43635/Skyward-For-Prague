//! Calculator: a small offline tool, ported from Skyward_raphael's tools.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalcOp {
    Add,
    Subtract,
    Multiply,
    Divide,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalcKey {
    Digit(u8),
    Decimal,
    Add,
    Subtract,
    Multiply,
    Divide,
    Equals,
    Clear,
    Backspace,
    Percent,
    Sign,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Calculator {
    display: String,
    expression: String,
    accumulator: Option<f64>,
    operator: Option<CalcOp>,
    waiting: bool,
    error: bool,
}

impl Default for Calculator {
    fn default() -> Self {
        Self { display: "0".into(), expression: String::new(), accumulator: None, operator: None, waiting: false, error: false }
    }
}

impl Calculator {
    pub fn display(&self) -> &str {
        &self.display
    }

    pub fn expression(&self) -> String {
        let Some(operator) = self.operator else { return self.expression.clone() };
        let symbol = match operator {
            CalcOp::Add => "+",
            CalcOp::Subtract => "−",
            CalcOp::Multiply => "×",
            CalcOp::Divide => "÷",
        };
        if self.waiting {
            format!("{} {symbol}", self.expression)
        } else {
            format!("{} {symbol} {}", self.expression, self.display)
        }
    }

    pub fn press(&mut self, key: CalcKey) {
        if self.error && key != CalcKey::Clear {
            *self = Self::default();
        }
        if self.operator.is_none() && matches!(key, CalcKey::Digit(_) | CalcKey::Decimal | CalcKey::Sign | CalcKey::Percent | CalcKey::Backspace) {
            self.expression.clear();
        }
        match key {
            CalcKey::Digit(d) if d < 10 => {
                if self.waiting || self.display == "0" {
                    self.display.clear();
                    self.waiting = false;
                }
                if self.display.len() < 18 {
                    self.display.push(char::from(b'0' + d));
                }
            }
            CalcKey::Decimal => {
                if self.waiting {
                    self.display = "0".into();
                    self.waiting = false;
                }
                if !self.display.contains('.') {
                    self.display.push('.');
                }
            }
            CalcKey::Clear => *self = Self::default(),
            CalcKey::Backspace => {
                if !self.waiting {
                    self.display.pop();
                    if self.display.is_empty() || self.display == "-" {
                        self.display = "0".into();
                    }
                }
            }
            CalcKey::Sign => {
                if self.waiting && self.operator.is_some() {
                    return;
                }
                if self.display != "0" {
                    if self.display.starts_with('-') {
                        self.display.remove(0);
                    } else {
                        self.display.insert(0, '-');
                    }
                }
            }
            CalcKey::Percent => {
                if self.waiting && self.operator.is_some() {
                    return;
                }
                if let Ok(value) = self.display.parse::<f64>() {
                    self.display = format_value(value / 100.0);
                }
            }
            CalcKey::Add | CalcKey::Subtract | CalcKey::Multiply | CalcKey::Divide => {
                let op = match key {
                    CalcKey::Add => CalcOp::Add,
                    CalcKey::Subtract => CalcOp::Subtract,
                    CalcKey::Multiply => CalcOp::Multiply,
                    CalcKey::Divide => CalcOp::Divide,
                    _ => unreachable!(),
                };
                let value = self.display.parse::<f64>().unwrap_or(0.0);
                if let (Some(left), Some(previous)) = (self.accumulator, self.operator) {
                    if !self.waiting {
                        let expression = self.expression();
                        if let Some(result) = calculate(left, value, previous) {
                            self.display = format_value(result);
                            self.expression = if expression.len() < 160 { format!("({expression})") } else { self.display.clone() };
                            self.accumulator = Some(result);
                        } else {
                            self.expression = expression;
                            self.operator = None;
                            self.display = "错误".into();
                            self.error = true;
                            return;
                        }
                    }
                } else {
                    self.accumulator = Some(value);
                    self.expression = self.display.clone();
                }
                self.operator = Some(op);
                self.waiting = true;
            }
            CalcKey::Equals => {
                let expression = self.expression();
                if let (Some(left), Some(op)) = (self.accumulator.take(), self.operator.take()) {
                    let right = self.display.parse::<f64>().unwrap_or(0.0);
                    self.expression = if self.waiting { format!("{expression} {} =", self.display) } else { format!("{expression} =") };
                    if let Some(result) = calculate(left, right, op) {
                        self.display = format_value(result);
                        self.waiting = true;
                    } else {
                        self.display = "错误".into();
                        self.error = true;
                    }
                }
            }
            CalcKey::Digit(_) => {}
        }
    }
}

fn calculate(left: f64, right: f64, op: CalcOp) -> Option<f64> {
    let result = match op {
        CalcOp::Add => left + right,
        CalcOp::Subtract => left - right,
        CalcOp::Multiply => left * right,
        CalcOp::Divide if right != 0.0 => left / right,
        CalcOp::Divide => return None,
    };
    result.is_finite().then_some(result)
}

fn format_value(value: f64) -> String {
    if !value.is_finite() {
        return "错误".into();
    }
    let mut text = format!("{value:.10}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" {
        "0".into()
    } else {
        text
    }
}
