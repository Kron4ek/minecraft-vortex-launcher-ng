**v1.1**
* Added Windows support.

**v1.2**
* Added a profile manager. You can now use different game directories within a single instance of the launcher. Each with its own settings, versions, mods, etc.
* Added automatic handling of Java runtimes. Downloading game files will also download the Java runtime that is sufficient to run the downloaded game version, and it will be used to launch the game by default. If you want, you can still use custom Java versions by enabling the "Use custom Java" option in the launcher settings.
* Minor changes to the graphical user interface.

**v1.2.1**
* Fixed launching legacy Minecraft versions that do not specify what Java runtime to use. The launcher now uses the jre-legacy runtime for such versions.
* When downloading game files, the launcher now downloads server.jar along with the client jar file.
* Removed the console window that appeared in the background when starting the launcher on Windows.
* Fixed a number of bugs in various parts of the launcher (see commits for details).
